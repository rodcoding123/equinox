import { useEffect, useRef, useState } from 'react';
import { Overlay } from './Overlay';
import {
  Check,
  ChevronDown,
  ChevronRight,
  Cpu,
  Download,
  ExternalLink,
  FlaskConical,
  KeyRound,
  RefreshCw,
  Search,
  SlidersHorizontal,
  Sparkles,
  Trash2,
  Trophy,
  UserCheck,
  X,
} from 'lucide-react';
import {
  api,
  AutoResearchResult,
  CatalogResponse,
  HfDiscoveredGem,
  ModelRecommendation,
  SetupStatus,
} from '../api';
import { fetchCached, getCached, invalidateCachedPrefix } from '../cache';
import { useLocale } from '../i18n';
import {
  buildCatalogInstallOptions,
  canUninstallCatalogModel,
  clearHfSearchState,
  createHfSearchState,
  createPendingUninstallConfirmation,
  formatInstallJobFeedback,
  HfSearchState,
  matchesPendingUninstallConfirmation,
  PendingUninstallConfirmation,
  reconcilePendingUninstallAfterCatalogRefresh,
  resolveCatalogInstallTargetId,
  settleAutoHfRefresh,
  settleManualHfSearch,
  startAutoHfRefresh,
  startManualHfSearch,
} from '../selectors';
import { ArenaPanel } from './ArenaPanel';

type UseCaseTab = 'for_you' | 'coding' | 'fast' | 'hf_radar';

interface Props {
  setup: SetupStatus | null;
  onRefresh: () => void;
  onToast: (msg: string) => void;
}

const PROFILE_ROLES = [
  { id: 'auto', label: 'Auto-detectar pelos meus projetos' },
  { id: 'fullstack', label: 'Full-Stack Dev' },
  { id: 'backend', label: 'Backend / Systems / APIs' },
  { id: 'gamedev', label: 'Game Dev / 3D / WebGL' },
  { id: 'data_ai', label: 'Dados / SQL / Python / IA' },
  { id: 'mobile', label: 'Mobile (Flutter / Swift / RN)' },
  { id: 'product_writing', label: 'Produto / Escrita / Negócios' },
];

const PROFILE_PRIORITIES = [
  { id: 'balanced', label: 'Equilíbrio Inteligente (qualidade + fluidez)' },
  { id: 'speed_multitask', label: 'Velocidade & Multitarefa (0 spill c/ várias IAs)' },
  { id: 'max_quality', label: 'Máxima Inteligência (teto real da GPU)' },
  { id: 'long_context', label: 'Contexto Longo (repos & docs grandes)' },
  { id: 'privacy_offline', label: 'Máximo Offline & Privacidade ($0)' },
];

const PROFILE_MULTITASK = [
  { id: 'auto', label: 'Auto-detectar (IAs conectadas + RAM)' },
  { id: 'heavy', label: 'Pesado — 2–3 IAs + IDE + navegador abertos' },
  { id: 'light', label: 'Leve — 1 IDE / foco único na GPU' },
];

const STACK_CHIPS = [
  'TypeScript',
  'React/Next',
  'Vue/Nuxt',
  'Rust',
  'Python',
  'SQL/Supabase',
  'Go',
  'PHP',
  'C#/.NET',
  'Java/Kotlin',
  'Flutter',
  'Swift',
  '3D/WebGL',
  'Unity/C#',
  'Unreal/C++',
];

function cleanCatalogModelName(raw: string): string {
  const s = (raw || '').trim();
  if (!s) return s;
  if (s.startsWith('hf:')) {
    const tail = s.slice(3).split('/').pop() || s.slice(3);
    const noExt = tail.replace(/-\d{5}-of-\d{5}\.gguf$/i, '').replace(/\.gguf$/i, '');
    const m = noExt.match(/^(.*?)(?:[-_](?:GSQ|RCO|UD|Q\d|IQ\d).*)$/i);
    const base = (m ? m[1] : noExt).replace(/[-_]+/g, ' ').trim();
    const q = noExt.match(/(IQ\d(?:_[A-Z0-9]+)?|Q\d(?:_[A-Z0-9_]+)?)/i);
    if (q) {
      return `${base} (${q[1].split('_')[0].toUpperCase()})`;
    }
    return base || tail;
  }
  return s
    .replace(/\s*\((?:MoE\s*[·•-]\s*)?Magnitude(?:\s+NVMe)?\)/gi, '')
    .replace(/\s+/g, ' ')
    .trim();
}

function fitTone(fit: string): 'green' | 'blue' | 'amber' | 'gray' {
  if (fit === 'ideal') return 'green';
  if (fit === 'good') return 'blue';
  if (fit === 'tight') return 'amber';
  return 'gray';
}

function fmtCompact(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
  return String(n);
}

function AxisBar({ label, value }: { label: string; value: number }) {
  const color = value >= 85 ? 'var(--eq-green)' : value >= 70 ? '#0066ff' : '#71717a';
  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 3, minWidth: 68 }}>
      <div
        style={{
          display: 'flex',
          justifyContent: 'space-between',
          fontSize: 10.5,
          color: 'var(--eq-ink-3)',
          fontVariantNumeric: 'tabular-nums',
        }}
      >
        <span>{label}</span>
        <strong style={{ color: 'var(--eq-ink-2)', fontWeight: 600 }}>{value}</strong>
      </div>
      <div style={{ height: 3, borderRadius: 99, background: 'rgba(0,0,0,0.07)', overflow: 'hidden' }}>
        <div
          style={{
            width: `${Math.max(6, Math.min(100, value))}%`,
            height: '100%',
            borderRadius: 99,
            background: color,
          }}
        />
      </div>
    </div>
  );
}

export function LocalModelExplorer({ setup, onRefresh, onToast }: Props) {
  const { t, tn, locale } = useLocale();
  const isEn = locale === 'en';
  const [section, setSection] = useState<'catalog' | 'arena'>('catalog');
  const [useCase, setUseCase] = useState<UseCaseTab>('for_you');
  const [onlyFitsGpu, setOnlyFitsGpu] = useState(true);
  const [catalog, setCatalog] = useState<CatalogResponse | null>(() => getCached('models:for_you'));
  const [loading, setLoading] = useState(() => !getCached('models:for_you'));
  const [refreshingIntel, setRefreshingIntel] = useState(false);
  const [expandedId, setExpandedId] = useState<string | null>(null);
  const [toolsOpen, setToolsOpen] = useState(false);

  const [autoRun, setAutoRun] = useState<AutoResearchResult | null>(
    () => getCached<{ latest_autoresearch: AutoResearchResult | null }>('kaizen')?.latest_autoresearch ?? null
  );
  const [busy, setBusy] = useState<string | null>(null);
  // H-05 + C12-H01: Immutable two-click confirmation tuple bound to (modelId, sourceRef, backend, endpoint)
  const [confirmDelete, setConfirmDelete] = useState<PendingUninstallConfirmation | null>(null);

  useEffect(() => {
    setConfirmDelete((prev) => reconcilePendingUninstallAfterCatalogRefresh(prev, catalog?.models));
  }, [catalog]);

  // Clean Profile Editor Modal state (hidden at rest!)
  const [profileModalOpen, setProfileModalOpen] = useState(false);
  const [pRole, setPRole] = useState('auto');
  const [pPriority, setPPriority] = useState('balanced');
  const [pLang, setPLang] = useState('pt');
  const [pMultitask, setPMultitask] = useState('auto');
  const [pStacks, setPStacks] = useState<string[]>([]);
  const [pFocusNote, setPFocusNote] = useState('');

  // Optional Artificial Analysis / LLM Insights API key popover (hidden at rest!)
  const [aaOpen, setAaOpen] = useState(false);
  const [aaKeyInput, setAaKeyInput] = useState('');

  // Live Hugging Face Radar search state
  const [hfQuery, setHfQuery] = useState('');
  const [hfSearchResults, setHfSearchResults] = useState<HfDiscoveredGem[] | null>(null);
  const [searchingHf, setSearchingHf] = useState(false);

  const catalogLoadSeqRef = useRef(0);
  const activeUseCaseRef = useRef<UseCaseTab>(useCase);
  activeUseCaseRef.current = useCase;

  async function loadCatalog(uc: UseCaseTab, forceRefresh = false) {
    // C16-M03: Reject obsolete tab requests BEFORE bumping sequence or toggling loading/refreshing state!
    if (uc !== activeUseCaseRef.current) return;
    const reqSeq = ++catalogLoadSeqRef.current;
    const apiUc = uc === 'hf_radar' ? 'for_you' : uc;
    const key = `models:${apiUc}`;
    const cached = getCached<CatalogResponse>(key);
    if (cached && !forceRefresh) {
      if (reqSeq === catalogLoadSeqRef.current && activeUseCaseRef.current === uc) {
        setCatalog(cached);
        setLoading(false);
      }
    }
    if (forceRefresh) setRefreshingIntel(true);
    else if (!cached && !catalog) setLoading(true);
    try {
      const res = await fetchCached(
        key,
        () => api.modelsRecommend(apiUc, forceRefresh),
        { maxAgeMs: 90_000, force: forceRefresh }
      );
      // C15-M08: Drop stale/out-of-order responses from previous catalog tabs!
      if (reqSeq !== catalogLoadSeqRef.current || activeUseCaseRef.current !== uc) return;
      setCatalog(res);
      setConfirmDelete((prev) => reconcilePendingUninstallAfterCatalogRefresh(prev, res.models));
      if (forceRefresh) {
        onToast(
          t(
            `Scores e perfil sincronizados: ${res.active_sources.join(' · ')}`,
            `Scores and profile synced: ${res.active_sources.join(' · ')}`
          )
        );
      }
    } catch (err) {
      if (reqSeq !== catalogLoadSeqRef.current || activeUseCaseRef.current !== uc) return;
      onToast(
        err instanceof Error
          ? err.message
          : t('Erro ao carregar catálogo local.', 'Failed to load local catalog.')
      );
    } finally {
      if (reqSeq === catalogLoadSeqRef.current && activeUseCaseRef.current === uc) {
        setLoading(false);
        setRefreshingIntel(false);
      }
    }
  }

  const hfStateRef = useRef<HfSearchState<HfDiscoveredGem>>(createHfSearchState<HfDiscoveredGem>());
  useEffect(() => {
    hfStateRef.current = { ...hfStateRef.current, query: hfQuery };
  }, [hfQuery]);

  function applyHfState(next: HfSearchState<HfDiscoveredGem>) {
    hfStateRef.current = next;
    setHfQuery(next.query);
    setHfSearchResults(next.results);
    setSearchingHf(next.searching);
  }

  // L4 + F-L01 + N-L01: Clear Hugging Face results immediately via the shared state machine
  // (advancing BOTH resultSeq and manualSeq so delayed responses cannot reappear or strand busy!).
  function clearHfSearch() {
    applyHfState(clearHfSearchState(hfStateRef.current));
  }

  // L4 + F-L01 + N-L01: Keep active Hugging Face search results synchronized after model activation,
  // install, or uninstall WITHOUT interfering with manual search loading ownership (`manualSeq`)!
  async function refreshActiveHfSearch() {
    const started = startAutoHfRefresh(hfStateRef.current);
    if (!started) return;
    hfStateRef.current = started.next;
    try {
      const r = await api.modelsHfSearch(started.query);
      applyHfState(settleAutoHfRefresh(hfStateRef.current, started.query, started.resultSeq, r.gems));
    } catch {
      // C10-L02: Failed background auto-refresh MUST preserve successful manual results!
      applyHfState(settleAutoHfRefresh(hfStateRef.current, started.query, started.resultSeq, null));
    }
  }

  useEffect(() => {
    loadCatalog(useCase, false);
  }, [useCase]);

  useEffect(() => {
    const onSetupDone = () => {
      invalidateCachedPrefix('models:');
      invalidateCachedPrefix('setup:');
      // C15-M05 + C16-M03: Use live `activeUseCaseRef.current` instead of stale closure `useCase`!
      loadCatalog(activeUseCaseRef.current, true);
      void refreshActiveHfSearch();
    };
    window.addEventListener('equinox:setup-done', onSetupDone);
    return () => window.removeEventListener('equinox:setup-done', onSetupDone);
  }, [useCase]);

  useEffect(() => {
    fetchCached('kaizen', () => api.kaizenDashboard(), { maxAgeMs: 45_000 })
      .then((k) => setAutoRun(k.latest_autoresearch))
      .catch(() => {});
  }, []);

  function openProfileModal() {
    const cfg = catalog?.profile?.configured;
    if (cfg) {
      setPRole(cfg.role || 'auto');
      setPPriority(cfg.priority || 'balanced');
      setPLang(cfg.language || 'pt');
      setPMultitask(cfg.multitask_load || 'auto');
      setPStacks(cfg.stacks?.length ? cfg.stacks : catalog?.profile?.detected_stacks ?? []);
      setPFocusNote(cfg.focus_note || '');
    }
    setProfileModalOpen(true);
  }

  function toggleStackChip(stack: string) {
    setPStacks((prev) =>
      prev.includes(stack) ? prev.filter((x) => x !== stack) : [...prev, stack].slice(0, 8)
    );
  }

  async function handleSaveProfile(e: React.FormEvent) {
    e.preventDefault();
    setBusy('save_profile');
    try {
      await api.updateUserProfile({
        role: pRole,
        priority: pPriority,
        language: pLang,
        multitask_load: pMultitask,
        stacks: pStacks,
        focus_note: pFocusNote.trim(),
      });
      setProfileModalOpen(false);
      invalidateCachedPrefix('models:');
      invalidateCachedPrefix('profile:');
      invalidateCachedPrefix('agora');
      await loadCatalog(activeUseCaseRef.current, true);
      onRefresh();
      onToast(
        t(
          'Perfil salvo e sincronizado com o Shared Brain e sugestões de IA!',
          'Profile saved and synced with Shared Brain and AI recommendations!'
        )
      );
    } catch (err) {
      onToast(
        err instanceof Error
          ? err.message
          : t('Erro ao salvar perfil.', 'Failed to save profile.')
      );
    } finally {
      setBusy(null);
    }
  }

  async function handleInstall(
    id: string,
    displayName: string,
    opts?: { backend?: string; endpoint?: string },
    busyKey?: string
  ) {
    setBusy(`inst_${busyKey || id}`);
    try {
      const res = await api.setupInstallModel(id, opts);
      invalidateCachedPrefix('models:');
      invalidateCachedPrefix('setup:');
      invalidateCachedPrefix('arena');
      invalidateCachedPrefix('topology');
      // C15-M05: Trigger mounted Arena replacement fetch whenever catalog invalidates Arena cache!
      window.dispatchEvent(new CustomEvent('equinox:arena-refresh'));
      const feedback = formatInstallJobFeedback(res, locale, displayName, opts?.backend);
      // F-M03: Suppress toast when a superseded activation returns empty feedback!
      if (feedback) onToast(feedback);
      onRefresh();
      await Promise.all([loadCatalog(activeUseCaseRef.current, true), refreshActiveHfSearch()]);
    } catch (err) {
      onToast(
        err instanceof Error
          ? err.message
          : t('Erro ao instalar modelo.', 'Failed to install/activate model.')
      );
    } finally {
      setBusy(null);
    }
  }

  async function handleUninstall(id: string, backend?: string, endpoint?: string) {
    // H-05: Never allow Magnitude models to hit the Ollama disk deletion endpoint!
    if (backend === 'magnitude') {
      onToast(
        t(
          'Modelos Magnitude não são removidos pelo Ollama; limpe a faixa Coder em Ajustes ou use o CLI do Magnitude.',
          'Magnitude models are not deleted via Ollama; clear the Coder lane in Settings or use the Magnitude CLI.'
        )
      );
      setConfirmDelete(null);
      return;
    }
    setBusy(`del_${id}`);
    try {
      // F-H02: Always propagate canonical target endpoint identity so destructive Ollama removal
      // targets the exact server shown in Studio (never defaulting blindly to :11434)!
      const r = await api.setupUninstallModel(id, backend, endpoint);
      invalidateCachedPrefix('models:');
      invalidateCachedPrefix('setup:');
      invalidateCachedPrefix('arena');
      invalidateCachedPrefix('topology');
      // C15-M05: Trigger mounted Arena replacement fetch whenever uninstall invalidates Arena cache!
      window.dispatchEvent(new CustomEvent('equinox:arena-refresh'));
      onToast(r.message);
      setConfirmDelete(null);
      onRefresh();
      await Promise.all([loadCatalog(activeUseCaseRef.current, true), refreshActiveHfSearch()]);
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao remover modelo.', 'Failed to remove model.'));
    } finally {
      setBusy(null);
    }
  }

  async function handleAutoresearch() {
    setBusy('autoresearch');
    try {
      const r = await api.autoresearchRun();
      setAutoRun(r);
      onToast(
        r.winner_model
          ? t(
              `Vencedor na sua GPU: ${r.winner_model}${r.winner_backend ? ` (${r.winner_backend})` : ''}.`,
              `Winner on your GPU: ${r.winner_model}${r.winner_backend ? ` (${r.winner_backend})` : ''}.`
            )
          : t(
              'Torneio concluído — nenhum modelo atingiu aprovação mínima.',
              'Shootout completed — no model passed the minimum threshold.'
            )
      );
      await loadCatalog(activeUseCaseRef.current, false);
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro no torneio local.', 'Local tournament failed.'));
    } finally {
      setBusy(null);
    }
  }

  async function handleSaveAaKey(e: React.FormEvent) {
    e.preventDefault();
    setBusy('aa_key');
    try {
      const r = await api.modelsIntelConfig(aaKeyInput.trim());
      onToast(
        locale === 'en'
          ? 'Artificial Analysis API key updated.'
          : r.message
      );
      setAaKeyInput('');
      setAaOpen(false);
      await loadCatalog(activeUseCaseRef.current, true);
    } catch (err) {
      onToast(
        err instanceof Error
          ? err.message
          : t('Erro ao salvar chave API.', 'Failed to save API key.')
      );
    } finally {
      setBusy(null);
    }
  }

  async function handleHfSearch(e: React.FormEvent) {
    e.preventDefault();
    const started = startManualHfSearch(hfStateRef.current, hfQuery);
    if (!started) {
      clearHfSearch();
      return;
    }
    applyHfState(started.next);
    try {
      const r = await api.modelsHfSearch(started.query);
      applyHfState(
        settleManualHfSearch(
          hfStateRef.current,
          started.query,
          started.resultSeq,
          started.manualSeq,
          r.gems
        )
      );
    } catch (err) {
      const isLatestManual = hfStateRef.current.manualSeq === started.manualSeq;
      applyHfState(
        settleManualHfSearch(
          hfStateRef.current,
          started.query,
          started.resultSeq,
          started.manualSeq,
          null
        )
      );
      if (isLatestManual) {
        onToast(
          err instanceof Error
            ? err.message
            : t('Erro ao buscar no Hugging Face.', 'Failed to search Hugging Face.')
        );
      }
    }
  }

  const allModels = catalog?.models ?? [];
  const filteredModels: ModelRecommendation[] = allModels
    .filter((m) => {
      if (onlyFitsGpu && m.fit === 'too_heavy' && !m.already_installed && !m.active) {
        return false;
      }
      return true;
    })
    .slice()
    .sort((a, b) => {
      if (a.active !== b.active) return a.active ? -1 : 1;
      const aAvail = a.already_installed || (a.install_method === 'magnitude' && Boolean(a.magnitude_assessed));
      const bAvail = b.already_installed || (b.install_method === 'magnitude' && Boolean(b.magnitude_assessed));
      if (aAvail !== bAvail) return aAvail ? -1 : 1;
      if (a.recommended !== b.recommended) return a.recommended ? -1 : 1;
      if (b.profile_match !== a.profile_match) return b.profile_match - a.profile_match;
      return b.scores.code - a.scores.code;
    });

  async function handleMagnitudeQuickAction(m: ModelRecommendation) {
    if (setup?.magnitude_online) {
      await handleInstall(
        m.source_ref,
        m.name,
        buildCatalogInstallOptions({
          id: m.id,
          source_ref: m.source_ref,
          install_method: m.install_method,
          recommended_backend: m.recommended_backend,
          target_endpoint: m.target_endpoint,
          installed_tag: m.installed_tag,
          already_installed: m.already_installed,
        }),
        m.id
      );
      return;
    }
    setBusy(`inst_${m.id}`);
    try {
      const res = await api.setupStartMagnitude();
      invalidateCachedPrefix('setup:');
      invalidateCachedPrefix('models:');
      invalidateCachedPrefix('topology');
      onRefresh();
      if (res.online) {
        await handleInstall(
          m.source_ref,
          m.name,
          buildCatalogInstallOptions({
            id: m.id,
            source_ref: m.source_ref,
            install_method: m.install_method,
            recommended_backend: m.recommended_backend,
            target_endpoint: m.target_endpoint,
            installed_tag: m.installed_tag,
            already_installed: m.already_installed,
          }),
          m.id
        );
      } else {
        onToast(
          res.message ||
            t(
              'Magnitude preparado! Clique novamente para ativar este modelo na faixa Coder.',
              'Magnitude ready! Click again to enable this model in your Coder lane.'
            )
        );
        await loadCatalog(activeUseCaseRef.current, true);
      }
    } catch (err) {
      onToast(
        err instanceof Error
          ? err.message
          : t('Não foi possível preparar o motor Magnitude agora.', 'Could not set up the Magnitude engine right now.')
      );
    } finally {
      setBusy(null);
    }
  }

  const hiddenCount = allModels.length - filteredModels.length;
  const gemsToDisplay = hfSearchResults ?? catalog?.hf_gems ?? [];
  const job = setup?.install_job;
  const activeDisplayRaw = setup?.dual_lane_active
    ? setup.coder_model || setup.active_local_model
    : setup?.active_local_model;
  const activeDisplayName = activeDisplayRaw
    ? cleanCatalogModelName(setup?.magnitude_model_labels?.[activeDisplayRaw] || activeDisplayRaw)
    : t('Nenhum modelo ativo', 'No active model');

  // M-02 + C2-M03 + C2-L03: Structured hardware-fit formatter evaluating `fit === 'too_heavy'`,
  // structured VRAM availability, and structured `placement` BEFORE any text heuristics so a valid
  // GPU+RAM hybrid (`GPU + RAM (híbrido)`, `vram_ram`) NEVER renders as CPU-only!
  const localizedFit = (fit: string | undefined, fitLabel: string, placement?: string) => {
    const lower = fitLabel.toLowerCase();
    const isTooHeavy =
      fit === 'too_heavy' ||
      lower.includes('exige') ||
      lower.includes('acima') ||
      lower.includes('excede') ||
      lower.includes('pesado');
    if (isTooHeavy) {
      if (lower.includes('gpu dedicada')) return t(fitLabel, 'Requires dedicated GPU');
      if (lower.includes('vram/ram') || lower.includes('ram')) return t(fitLabel, 'Exceeds GPU/RAM');
      return t(fitLabel, 'Exceeds GPU');
    }
    const isCpuOnlyHardware =
      (catalog?.effective_vram_gb ?? 0) <= 0 ||
      lower.includes('cpu');
    if (isCpuOnlyHardware) {
      return fit === 'tight'
        ? t(fitLabel, 'Tight RAM fit (CPU)')
        : t(fitLabel, 'Fits RAM (CPU)');
    }
    if (placement === 'vram_ram_nvme' || lower.includes('tier') || lower.includes('nvme')) {
      return t(fitLabel, 'VRAM + RAM/NVMe');
    }
    if (placement === 'vram_ram' || lower.includes('híbrido') || lower.includes('gpu + ram')) {
      return t(fitLabel, 'VRAM + RAM');
    }
    if (fit === 'tight' || lower.includes('justo') || lower.includes('tight')) {
      return t(fitLabel, 'Tight fit');
    }
    if (fit === 'ideal' || fit === 'good' || placement === 'vram_only') {
      return t(fitLabel, 'Fits VRAM');
    }
    return t(fitLabel, 'Compatible');
  };

  const localizedFitDetail = (m: ModelRecommendation) => {
    if (locale !== 'en') return m.fit_detail_pt;
    if (m.fit === 'too_heavy') {
      return `Needs ~${m.total_vram_needed_gb.toFixed(1)} GB total memory — exceeds your current hardware budget.`;
    }
    if ((catalog?.effective_vram_gb ?? 0) <= 0) {
      return `Runs on system RAM (CPU-only, ~${m.total_vram_needed_gb.toFixed(1)} GB weights + context).`;
    }
    if (m.ram_spill_gb > 0) {
      return `~${m.size_gb.toFixed(1)} GB weights + ${m.kv_cache_gb.toFixed(1)} GB KV (~${m.ram_spill_gb.toFixed(1)} GB RAM spillover).`;
    }
    return `Fits in GPU VRAM (~${m.total_vram_needed_gb.toFixed(1)} GB weights + KV cache, 0 RAM spill).`;
  };

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
      {/* Top 2-Mode Switcher: Modelos <-> Benchmark */}
      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 10, flexWrap: 'wrap' }}>
        <div className="eq-seg">
          <button
            className={`eq-seg-btn ${section === 'catalog' ? 'active' : ''}`}
            onClick={() => setSection('catalog')}
          >
            <Cpu size={12} style={{ marginRight: 5, verticalAlign: '-1px' }} />
            {t('Modelos', 'Models')}
          </button>
          <button
            className={`eq-seg-btn ${section === 'arena' ? 'active' : ''}`}
            onClick={() => setSection('arena')}
          >
            <FlaskConical size={12} style={{ marginRight: 5, verticalAlign: '-1px' }} />
            {t('Benchmark', 'Benchmark')}
          </button>
        </div>
      </div>

      {section === 'arena' ? (
        <ArenaPanel onRefresh={onRefresh} onToast={onToast} />
      ) : (
        <>
          {/* 1. Single Calm Hero Card */}
          <div className="st-panel">
            <div className="st-row" style={{ flexWrap: 'wrap', gap: 10 }}>
              <div style={{ minWidth: 0, flex: '1 1 200px' }}>
                <div className="st-row-title" style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                  <span className={`eq-dot ${activeDisplayRaw ? 'green' : 'gray'}`} />
                  <span style={{ overflowWrap: 'anywhere' }}>{activeDisplayName}</span>
                </div>
                <div className="st-row-sub" style={{ marginTop: 2 }}>
                  {catalog
                    ? (() => {
                        const rawTier = isEn
                          ? catalog.hardware_tier_label
                              .replace(/úteis/gi, 'usable')
                              .replace(/útil/gi, 'usable')
                          : catalog.hardware_tier_label;
                        const tierHasVram = /VRAM/i.test(rawTier);
                        return catalog.usable_vram_gb > 0
                          ? tierHasVram
                            ? rawTier
                            : `${catalog.usable_vram_gb.toFixed(1)} GB VRAM · ${rawTier}`
                          : `${catalog.ram_gb.toFixed(0)} GB RAM · ${rawTier}`;
                      })()
                    : t('Detectando hardware local…', 'Detecting local hardware…')}
                  {setup?.dual_lane_active &&
                    setup.active_local_model &&
                    setup.active_local_model !== activeDisplayRaw && (
                      <> · {t('Rápido', 'Fast')}: {cleanCatalogModelName(setup.active_local_model)}</>
                    )}
                </div>
              </div>

              <div style={{ display: 'flex', gap: 6, flexShrink: 0, alignItems: 'center' }}>
                <button
                  type="button"
                  className="eq-btn soft sm"
                  title={t('Testar latência da GPU local agora', 'Test local GPU latency now')}
                  onClick={async () => {
                    const r = await api.setupTestLocal();
                    onToast(
                      r.ok
                        ? t(
                            `GPU respondeu em ${r.latency_ms}ms (${cleanCatalogModelName(r.model)}).`,
                            `GPU responded in ${r.latency_ms}ms (${cleanCatalogModelName(r.model)}).`
                          )
                        : r.reply
                    );
                  }}
                >
                  {t('Testar', 'Test')}
                </button>
                <button
                  type="button"
                  className={`eq-btn sm ${toolsOpen ? 'soft' : 'ghost'}`}
                  aria-expanded={toolsOpen}
                  onClick={() => setToolsOpen((v) => !v)}
                >
                  <SlidersHorizontal size={12} /> {t('Opções', 'Options')}
                </button>
              </div>
            </div>

            {/* Quiet collapsible Options bar */}
            {toolsOpen && (
              <div
                className="st-row"
                style={{
                  background: 'var(--eq-canvas)',
                  borderTop: '1px solid var(--eq-line)',
                  gap: 6,
                  flexWrap: 'wrap',
                  paddingTop: 9,
                  paddingBottom: 9,
                }}
              >
                <button type="button" className="eq-btn soft sm" onClick={openProfileModal}>
                  <SlidersHorizontal size={11} /> {t('Editar perfil', 'Edit profile')}
                </button>
                <button
                  type="button"
                  className="eq-btn soft sm"
                  disabled={refreshingIntel}
                  onClick={() => loadCatalog(activeUseCaseRef.current, true)}
                >
                  <RefreshCw size={11} className={refreshingIntel ? 'spin' : ''} />
                  {refreshingIntel ? t('Sincronizando…', 'Syncing…') : t('Atualizar scores', 'Refresh scores')}
                </button>
                <button
                  type="button"
                  className="eq-btn soft sm"
                  disabled={busy === 'autoresearch'}
                  onClick={handleAutoresearch}
                >
                  <Trophy size={11} /> {busy === 'autoresearch' ? t('Testando…', 'Testing…') : t('Torneio rápido', 'Quick shootout')}
                </button>
                <button
                  type="button"
                  className={`eq-btn sm ${catalog?.aa_key_configured ? 'soft' : 'ghost'}`}
                  onClick={() => setAaOpen((v) => !v)}
                >
                  <KeyRound size={11} /> {catalog?.aa_key_configured ? t('AA Ativo', 'AA Active') : t('API AA', 'AA API')}
                </button>
              </div>
            )}

            {/* Optional Artificial Analysis / LLM Insights Free Key Drawer (tucked away at rest!) */}
            {aaOpen && (
              <form
                onSubmit={handleSaveAaKey}
                className="st-row"
                style={{ background: 'var(--eq-canvas)', gap: 8, flexWrap: 'wrap', borderTop: '1px solid var(--eq-line)' }}
              >
                <div style={{ flex: 1, minWidth: 220 }}>
                  <div style={{ fontSize: 12, fontWeight: 600, marginBottom: 4 }}>
                    {t(
                      'Artificial Analysis / LLM Insights API (gratuita em artificialanalysis.ai)',
                      'Artificial Analysis / LLM Insights API (free at artificialanalysis.ai)'
                    )}
                  </div>
                  <input
                    type="password"
                    className="eq-input"
                    placeholder={t(
                      'Cole sua x-api-key (ou deixe vazio para remover)…',
                      'Paste your x-api-key (or leave blank to remove)…'
                    )}
                    value={aaKeyInput}
                    onChange={(e) => setAaKeyInput(e.target.value)}
                  />
                </div>
                <div style={{ display: 'flex', gap: 6, alignSelf: 'flex-end' }}>
                  <button type="button" className="eq-btn soft sm" onClick={() => setAaOpen(false)}>
                    {t('Fechar', 'Close')}
                  </button>
                  <button type="submit" className="eq-btn primary sm" disabled={busy === 'aa_key'}>
                    {t('Salvar & sincronizar', 'Save & sync')}
                  </button>
                </div>
              </form>
            )}

            {/* Live Download Progress */}
            {job && job.state === 'running' && (
              <div style={{ padding: '10px 16px', borderTop: '1px solid var(--eq-line)', background: 'var(--eq-canvas)' }}>
                <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 12, fontWeight: 600, marginBottom: 5 }}>
                  <span>{job.step}</span>
                  <span className="mono">{job.percent}%</span>
                </div>
                <div className="st-track" style={{ marginBottom: 4 }}>
                  <div className="st-track-fill" style={{ width: `${Math.max(4, job.percent)}%`, background: '#0066ff' }} />
                </div>
                <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>{job.message}</div>
              </div>
            )}

            {/* AutoResearch Local Tournament Winner */}
            {autoRun && autoRun.winner_model && (
              <div
                className="st-row"
                style={{
                  background: 'var(--eq-green-bg)',
                  borderTop: '1px solid var(--eq-line)',
                  flexWrap: 'wrap',
                  gap: 10,
                }}
              >
                <div style={{ minWidth: 0, flex: '1 1 220px', overflowWrap: 'anywhere' }}>
                  <div className="st-row-title" style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                    <span>
                      {t('Vencedor no seu PC:', 'Winner on your PC:')}{' '}
                      <span className="mono">{cleanCatalogModelName(autoRun.winner_model)}</span>
                    </span>
                  </div>
                  <div className="st-row-sub" style={{ overflowWrap: 'anywhere' }}>
                    {t(
                      autoRun.summary_pt,
                      `${cleanCatalogModelName(autoRun.winner_model)} led across ${autoRun.tasks_count} coding & JSON tasks.`
                    )}
                  </div>
                </div>
                <button
                  type="button"
                  className="eq-btn primary sm"
                  style={{ flexShrink: 0 }}
                  disabled={busy === `inst_${autoRun.winner_model}` || job?.state === 'running'}
                  onClick={() =>
                    handleInstall(autoRun.winner_model, cleanCatalogModelName(autoRun.winner_model), {
                      backend: autoRun.winner_backend || undefined,
                      endpoint: autoRun.winner_endpoint || undefined,
                    })
                  }
                >
                  {t('Usar', 'Use')}
                </button>
              </div>
            )}
          </div>

          {/* 2. Calm 4-Tab Unified Filter Bar */}
          <div
            style={{
              display: 'flex',
              alignItems: 'center',
              justifyContent: 'space-between',
              gap: 10,
              flexWrap: 'wrap',
            }}
          >
            <div className="eq-seg" style={{ flexWrap: 'wrap' }}>
              {(
                [
                  ['for_you', t('Recomendados', 'Recommended')],
                  ['coding', t('Código', 'Coding')],
                  ['fast', t('Rápidos', 'Fast')],
                  ['hf_radar', t('Explorar', 'Explore')],
                ] as const
              ).map(([id, label]) => (
                <button
                  key={id}
                  className={`eq-seg-btn ${useCase === id ? 'active' : ''}`}
                  onClick={() => setUseCase(id)}
                >
                  {id === 'for_you' && <Sparkles size={11} style={{ marginRight: 4, verticalAlign: '-1px' }} />}
                  {label}
                </button>
              ))}
            </div>

            {useCase !== 'hf_radar' && (
              <button
                className={`eq-btn sm ${onlyFitsGpu ? 'soft' : 'ghost'}`}
                onClick={() => setOnlyFitsGpu((v) => !v)}
                title={t('Oculta modelos que excedem seu hardware', 'Hides models exceeding your hardware')}
              >
                {onlyFitsGpu
                  ? t(
                      `Cabe no meu PC${hiddenCount > 0 ? ` (+${hiddenCount})` : ''}`,
                      `Fits my PC${hiddenCount > 0 ? ` (+${hiddenCount})` : ''}`
                    )
                  : t('Mostrando todos', 'Showing all')}
              </button>
            )}
          </div>

          {/* 3A. CURATED + LIVE-ENRICHED + PROFILE-SCORED MODEL LIST */}
          {useCase !== 'hf_radar' ? (
            loading && !catalog ? (
              <div className="eq-empty">
                {t(
                  'Analisando perfil, VRAM real e sincronizando scores…',
                  'Analyzing profile, real VRAM, and syncing scores…'
                )}
              </div>
            ) : (
              <div className="st-panel">
                {filteredModels.map((m) => {
                  const isOpen = expandedId === m.id;
                  const usable = Math.max(1, catalog?.usable_vram_gb || 16);
                  const weightsPct = Math.min(100, (m.size_gb / usable) * 100);
                  const kvPct = Math.min(100 - weightsPct, (m.kv_cache_gb / usable) * 100);

                  return (
                    <div key={m.id} style={{ borderBottom: '1px solid var(--eq-line)' }}>
                      {/* Scannable Row (strictly 2 calm lines + 1 unified action) */}
                      <div
                        className="st-row clickable"
                        style={{ borderBottom: 'none', alignItems: 'center', paddingTop: 12, paddingBottom: 12 }}
                        onClick={() => setExpandedId(isOpen ? null : m.id)}
                      >
                        <div style={{ display: 'flex', alignItems: 'center', gap: 10, flex: 1, minWidth: 0 }}>
                          <div style={{ color: 'var(--eq-ink-4)', flexShrink: 0 }}>
                            {isOpen ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
                          </div>

                          <div style={{ flex: 1, minWidth: 0 }}>
                            {/* Line 1: Clean Model Name + quiet status badges */}
                            <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                              <span className="st-row-title" style={{ overflowWrap: 'anywhere' }}>
                                {isEn
                                  ? cleanCatalogModelName(m.name).replace(/Híbrido/g, 'Hybrid').replace(/híbrido/g, 'hybrid')
                                  : cleanCatalogModelName(m.name)}
                              </span>
                              {m.active ? (
                                <span className="eq-pill green" style={{ fontSize: 10.5 }}>
                                  {t('Ativo', 'Active')}
                                </span>
                              ) : (m.already_installed || (m.install_method === 'magnitude' && Boolean(m.magnitude_assessed))) ? (
                                <span className="eq-pill green" style={{ fontSize: 10.5 }}>
                                  {t('Disponível', 'Available')}
                                </span>
                              ) : m.recommended ? (
                                <span className="eq-pill blue" style={{ fontSize: 10.5 }}>
                                  {t('Recomendado', 'Recommended')}
                                </span>
                              ) : null}
                              {(m.install_method === 'magnitude' || m.recommended_backend === 'magnitude') && (
                                <span className="eq-pill gray" style={{ fontSize: 10, padding: '1px 6px' }}>
                                  Magnitude
                                </span>
                              )}
                            </div>

                            {/* Line 2: Calm single metadata line */}
                            <div
                              className="st-row-sub"
                              style={{ marginTop: 2, fontVariantNumeric: 'tabular-nums' }}
                            >
                              {(isEn
                                ? m.params_label
                                    .replace(/ativos/gi, 'active')
                                    .replace(/ativo/gi, 'active')
                                    .replace(/Híbrido/g, 'Hybrid')
                                    .replace(/híbrido/g, 'hybrid')
                                    .replace(/Efetivo/g, 'Effective')
                                : m.params_label)} · {m.size_gb.toFixed(1)} GB · {localizedFit(m.fit, m.fit_label, m.placement)} · {isEn ? m.speed_hint.replace(/Híbrido/g, 'Hybrid').replace(/híbrido/g, 'hybrid') : m.speed_hint}
                              {m.arena_perf ? ` · Arena ${m.arena_perf.best_score.toFixed(0)}/100` : ''}
                            </div>
                          </div>
                        </div>

                        {/* Right Unified Action Column (`H-05` + `M-12`: Magnitude never shows Ollama delete) */}
                        <div
                          style={{ display: 'flex', alignItems: 'center', gap: 6, flexShrink: 0 }}
                          onClick={(e) => e.stopPropagation()}
                        >
                          {(() => {
                            const isMagRow =
                              m.install_method === 'magnitude' || m.recommended_backend === 'magnitude';
                            const canDeleteDisk = canUninstallCatalogModel(m);
                            const installTargetId = resolveCatalogInstallTargetId(m);
                            const cleanName = cleanCatalogModelName(m.name);
                            return (
                              <>
                                {!m.active && (
                                  <button
                                    type="button"
                                    className={`eq-btn sm ${m.recommended || m.already_installed ? 'primary' : 'soft'}`}
                                    disabled={busy === `inst_${m.id}` || job?.state === 'running' || installTargetId === null}
                                    title={
                                      installTargetId === null
                                        ? t(
                                            'Múltiplas tags Ollama instaladas — escolha a tag exata antes de ativar.',
                                            'Multiple Ollama tags installed — select the exact tag before activating.'
                                          )
                                        : undefined
                                    }
                                    onClick={() => {
                                      if (!installTargetId) return;
                                      if (isMagRow) {
                                        handleMagnitudeQuickAction(m);
                                        return;
                                      }
                                      handleInstall(
                                        installTargetId,
                                        cleanName,
                                        buildCatalogInstallOptions(m),
                                        m.id
                                      );
                                    }}
                                  >
                                    {!m.already_installed && <Download size={12} />}
                                    {m.already_installed
                                      ? t('Usar', 'Use')
                                      : t('Baixar', 'Download')}
                                  </button>
                                )}
                                {canDeleteDisk &&
                                  (matchesPendingUninstallConfirmation(confirmDelete, m) && confirmDelete ? (
                                    <div style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                                      <button
                                        type="button"
                                        className="eq-btn danger sm"
                                        title={
                                          confirmDelete.endpoint
                                            ? t(
                                                `Remover ${confirmDelete.installedTag || confirmDelete.modelId} de ${confirmDelete.endpoint}`,
                                                `Remove ${confirmDelete.installedTag || confirmDelete.modelId} from ${confirmDelete.endpoint}`
                                              )
                                            : confirmDelete.installedTag
                                              ? t(
                                                  `Remover ${confirmDelete.installedTag}`,
                                                  `Remove ${confirmDelete.installedTag}`
                                                )
                                              : undefined
                                        }
                                        disabled={busy === `del_${confirmDelete.deleteTargetId}`}
                                        onClick={() => {
                                          if (!matchesPendingUninstallConfirmation(confirmDelete, m)) {
                                            setConfirmDelete(null);
                                            return;
                                          }
                                          handleUninstall(
                                            confirmDelete.deleteTargetId,
                                            confirmDelete.backend,
                                            confirmDelete.endpoint
                                          );
                                        }}
                                      >
                                        {busy === `del_${confirmDelete.deleteTargetId}`
                                          ? t('Removendo…', 'Removing…')
                                          : t('Confirmar', 'Confirm')}
                                      </button>
                                      <button
                                        type="button"
                                        className="eq-btn ghost sm"
                                        disabled={busy === `del_${confirmDelete.deleteTargetId}`}
                                        onClick={() => setConfirmDelete(null)}
                                      >
                                        {t('Cancelar', 'Cancel')}
                                      </button>
                                    </div>
                                  ) : (
                                    <button
                                      type="button"
                                      className="st-icon-btn"
                                      title={t('Remover modelo do disco', 'Remove model from disk')}
                                      aria-label={t('Remover modelo do disco', 'Remove model from disk')}
                                      disabled={busy === `del_${m.id}`}
                                      onClick={() => {
                                        const pending = createPendingUninstallConfirmation(m);
                                        if (pending) setConfirmDelete(pending);
                                      }}
                                    >
                                      <Trash2 size={13} />
                                    </button>
                                  ))}
                              </>
                            );
                          })()}
                        </div>
                      </div>

                      {/* Expanded Progressive Disclosure Panel */}
                      {isOpen && (
                        <div
                          style={{
                            padding: '12px 18px 16px 38px',
                            background: 'var(--eq-canvas)',
                            borderTop: '1px solid var(--eq-line)',
                            display: 'flex',
                            flexDirection: 'column',
                            gap: 12,
                          }}
                        >
                          {/* 4-Axis Capability Bars (tucked neatly inside expanded view) */}
                          <div
                            style={{
                              display: 'grid',
                              gridTemplateColumns: 'repeat(auto-fit, minmax(88px, 1fr))',
                              gap: 12,
                            }}
                          >
                            <AxisBar label={t('Código', 'Code')} value={m.scores.code} />
                            <AxisBar label={t('Agentes', 'Agents')} value={m.scores.agents} />
                            <AxisBar label={t('Raciocínio', 'Reasoning')} value={m.scores.reasoning} />
                            <AxisBar label={t('Eficiência', 'Efficiency')} value={m.scores.efficiency} />
                          </div>

                          {m.profile_reasons_pt?.length > 0 && (
                            <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                              {m.profile_reasons_pt.map((r) => (
                                <span key={r} className="eq-pill blue" style={{ fontSize: 11 }}>
                                  {r}
                                </span>
                              ))}
                            </div>
                          )}

                          {/* Honest Rationale + Caveat */}
                          <div className="eq-grid-2-resp">
                            <div>
                              <div style={{ fontSize: 11, fontWeight: 600, color: 'var(--eq-ink-3)', textTransform: 'uppercase', letterSpacing: '0.03em' }}>
                                Por que escolher
                              </div>
                              <div style={{ fontSize: 12.5, color: 'var(--eq-ink)', marginTop: 3, lineHeight: 1.45 }}>
                                {m.reason}
                              </div>
                              <div style={{ fontSize: 12, color: 'var(--eq-ink-2)', marginTop: 4 }}>
                                {m.why_for_you_pt}
                              </div>
                            </div>
                            <div>
                              <div style={{ fontSize: 11, fontWeight: 600, color: 'var(--eq-ink-3)', textTransform: 'uppercase', letterSpacing: '0.03em' }}>
                                Trade-off honesto
                              </div>
                              <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', marginTop: 3, lineHeight: 1.45 }}>
                                {m.tradeoff}
                              </div>

                              {/* Visual VRAM Budget Bar */}
                              <div style={{ marginTop: 10 }}>
                                <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 11, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                                  <span>{t('Memória estimada (pesos + contexto)', 'Estimated memory (weights + context)')}</span>
                                  <span className="mono">{m.total_vram_needed_gb.toFixed(1)} GB</span>
                                </div>
                                <div style={{ display: 'flex', height: 6, borderRadius: 99, background: 'rgba(0,0,0,0.08)', overflow: 'hidden', gap: 1 }}>
                                  <div style={{ width: `${weightsPct}%`, background: m.ram_spill_gb > 0 ? '#b45309' : '#111111' }} />
                                  {kvPct > 0 && <div style={{ width: `${kvPct}%`, background: '#0066ff' }} />}
                                </div>
                                <div style={{ fontSize: 11, color: 'var(--eq-ink-3)', marginTop: 3 }}>
                                  {localizedFitDetail(m)}
                                </div>
                              </div>
                            </div>
                          </div>

                          {/* Benchmarks + Real Local Telemetry */}
                          <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fit, minmax(170px, 1fr))', gap: 8 }}>
                            {m.benchmarks.map((b) => (
                              <div
                                key={`${b.label}-${b.benchmark}`}
                                style={{
                                  background: 'var(--eq-card)',
                                  border: '1px solid var(--eq-line)',
                                  borderRadius: 8,
                                  padding: '8px 10px',
                                }}
                              >
                                <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 11.5 }}>
                                  <span style={{ fontWeight: 600 }}>{b.label}</span>
                                  <strong className="mono">{b.display}</strong>
                                </div>
                                <div style={{ fontSize: 10.5, color: 'var(--eq-ink-3)', marginTop: 2 }}>
                                  {b.benchmark} {b.source ? `· ${b.source}` : ''}
                                </div>
                                <div style={{ height: 3, borderRadius: 99, background: 'rgba(0,0,0,0.06)', marginTop: 5 }}>
                                  <div
                                    style={{
                                      width: `${Math.max(4, Math.min(100, b.score))}%`,
                                      height: '100%',
                                      borderRadius: 99,
                                      background: b.score >= 75 ? 'var(--eq-green)' : '#0066ff',
                                    }}
                                  />
                                </div>
                              </div>
                            ))}
                          </div>

                          {/* Real Machine Performance + HF Link Footer */}
                          <div
                            style={{
                              display: 'flex',
                              alignItems: 'center',
                              justifyContent: 'space-between',
                              gap: 10,
                              flexWrap: 'wrap',
                              fontSize: 11.5,
                              color: 'var(--eq-ink-3)',
                            }}
                          >
                            <div>
                              {m.local_perf ? (
                                <span style={{ color: 'var(--eq-green)', fontWeight: 600 }}>
                                  {t(
                                    `Telemetria real neste PC: ${tn(m.local_perf.tasks_run, ['tarefa', 'tarefas'], ['task', 'tasks'])} · nota ${m.local_perf.avg_quality}/100 · ${m.local_perf.success_rate_pct.toFixed(0)}% sucesso · ${m.local_perf.avg_duration_secs.toFixed(0)}s médios`,
                                    `Live telemetry on this PC: ${tn(m.local_perf.tasks_run, ['tarefa', 'tarefas'], ['task', 'tasks'])} · score ${m.local_perf.avg_quality}/100 · ${m.local_perf.success_rate_pct.toFixed(0)}% pass · ${m.local_perf.avg_duration_secs.toFixed(0)}s avg`
                                  )}
                                </span>
                              ) : (
                                <span>{t('Tag Ollama:', 'Ollama tag:')} <code className="mono">{m.source_ref}</code></span>
                              )}
                            </div>
                            {m.hf_repo && (
                              <a
                                href={`https://huggingface.co/${m.hf_repo}`}
                                target="_blank"
                                rel="noreferrer"
                                style={{
                                  display: 'inline-flex',
                                  alignItems: 'center',
                                  gap: 4,
                                  color: '#0066ff',
                                  textDecoration: 'none',
                                  fontWeight: 500,
                                }}
                              >
                                {t('Ver no Hugging Face', 'View on Hugging Face')} <ExternalLink size={11} />
                              </a>
                            )}
                          </div>
                        </div>
                      )}
                    </div>
                  );
                })}
              </div>
            )
          ) : (
            /* 3B. LIVE HUGGING FACE HIDDEN-GEM RADAR (1-click hf.co pull via Ollama!) */
            <div style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
              <form onSubmit={handleHfSearch} style={{ display: 'flex', gap: 8 }}>
                <div style={{ position: 'relative', flex: 1 }}>
                  <Search
                    size={13}
                    color="var(--eq-ink-3)"
                    style={{ position: 'absolute', left: 10, top: '50%', transform: 'translateY(-50%)' }}
                  />
                  <input
                    className="eq-input"
                    style={{ paddingLeft: 30, width: '100%' }}
                    placeholder={t(
                      'Buscar qualquer GGUF no Hugging Face (ex: bonsai, seed-coder, qwen3.8, mimo, glm)…',
                      'Search any GGUF on Hugging Face (e.g. bonsai, seed-coder, qwen3.8, mimo, glm)…'
                    )}
                    value={hfQuery}
                    onChange={(e) => setHfQuery(e.target.value)}
                  />
                </div>
                <button type="submit" className="eq-btn primary sm" disabled={searchingHf}>
                  {searchingHf ? t('Buscando…', 'Searching…') : t('Buscar HF', 'Search HF')}
                </button>
                {hfSearchResults && (
                  <button
                    type="button"
                    className="eq-btn soft sm"
                    onClick={clearHfSearch}
                  >
                    Radar
                  </button>
                )}
              </form>

              <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                {hfSearchResults
                  ? t(
                      `${tn(hfSearchResults.length, ['modelo GGUF encontrado', 'modelos GGUF encontrados'], ['GGUF model found', 'GGUF models found'])} no Hugging Face (filtrados de spam/NSFW e avaliados para sua GPU).`,
                      `${tn(hfSearchResults.length, ['modelo GGUF encontrado', 'modelos GGUF encontrados'], ['GGUF model found', 'GGUF models found'])} on Hugging Face (filtered and scored for your GPU).`
                    )
                  : t(
                      'Radar ao vivo do Hugging Face: ajustado ao seu perfil e ranqueado por Gem Score (aprovação real ÷ hype + contexto longo + encaixe na sua VRAM). Qualquer item instala em 1 clique via Ollama (`hf.co/...`).',
                      'Live Hugging Face radar: tailored to your profile and ranked by Gem Score (real approval vs hype + long context + VRAM fit). Every pick installs in 1 click via Ollama (`hf.co/...`).'
                    )}
              </div>

              <div className="st-panel">
                {gemsToDisplay.length === 0 ? (
                  <div className="eq-empty" style={{ padding: 24 }}>
                    {t(
                      'Nenhum GGUF retornado agora — clique em Scores acima para sincronizar ao vivo.',
                      'No GGUFs returned right now — click Scores above to sync live.'
                    )}
                  </div>
                ) : (
                  gemsToDisplay.map((g) => (
                    <div key={g.repo_id} className="st-row">
                      <div style={{ minWidth: 0, flex: 1 }}>
                        <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                          <span className="st-row-title">{g.display_name}</span>
                          <span
                            className="eq-pill"
                            style={{ background: 'rgba(109, 40, 217, 0.08)', color: 'var(--eq-accent-purple)' }}
                          >
                            Gem {g.gem_score}
                          </span>
                          <span className={`eq-pill ${fitTone(g.fit)}`}>{localizedFit(g.fit, g.fit_label)}</span>
                          {g.active && <span className="eq-pill green">{t('Ativo', 'Active')}</span>}
                        </div>
                        <div className="st-row-sub" style={{ marginTop: 2 }}>
                          {t(g.why_gem_pt, `Community GGUF · Gem Score ${g.gem_score} · ${fmtCompact(g.downloads)} downloads.`)}
                        </div>
                        <div
                          style={{
                            display: 'flex',
                            alignItems: 'center',
                            gap: 8,
                            marginTop: 4,
                            fontSize: 11,
                            color: 'var(--eq-ink-3)',
                          }}
                        >
                          <a
                            href={`https://huggingface.co/${g.repo_id}`}
                            target="_blank"
                            rel="noreferrer"
                            className="mono"
                            style={{ color: '#0066ff', textDecoration: 'none', display: 'inline-flex', alignItems: 'center', gap: 3 }}
                          >
                            {g.repo_id} <ExternalLink size={10} />
                          </a>
                          <span>· {fmtCompact(g.downloads)} downloads</span>
                        </div>
                      </div>
                      <div style={{ display: 'flex', gap: 6, flexShrink: 0 }}>
                        {!g.active && (() => {
                          // C15-M06: For installed HF Radar models, submit exact resolved `installed_tag`
                          // (or disable on ambiguity — never submit a bare prefix!).
                          const hfTargetId = g.already_installed
                            ? (g.installed_tag?.trim() || null)
                            : g.ollama_pull_ref;
                          return (
                            <button
                              className="eq-btn soft sm"
                              disabled={
                                busy === `inst_${g.ollama_pull_ref}` ||
                                job?.state === 'running' ||
                                hfTargetId === null
                              }
                              title={
                                hfTargetId === null
                                  ? t(
                                      'Múltiplas tags Ollama instaladas — escolha a tag exata antes de ativar.',
                                      'Multiple Ollama tags installed — select the exact tag before activating.'
                                    )
                                  : undefined
                              }
                              onClick={() => {
                                if (!hfTargetId) return;
                                handleInstall(
                                  hfTargetId,
                                  g.display_name,
                                  {
                                    backend: 'ollama',
                                    endpoint: g.target_endpoint || undefined,
                                  },
                                  g.ollama_pull_ref
                                );
                              }}
                            >
                              <Download size={12} /> {g.already_installed ? t('Usar', 'Use') : t('Baixar', 'Download')}
                            </button>
                          );
                        })()}
                      </div>
                    </div>
                  ))
                )}
              </div>
            </div>
          )}

          {/* MODAL: 10-Second Live User Profile Editor (hidden at rest!) */}
          <Overlay
            open={profileModalOpen}
            onClose={() => setProfileModalOpen(false)}
            variant="modal"
            ariaLabel="AI Usage Profile"
            style={{ maxWidth: 540 }}
          >
                <div className="st-drawer-head">
                  <h3 className="st-drawer-title">Seu Perfil Vivo de Uso de IA</h3>
                  <button className="st-icon-btn" aria-label="Close" onClick={() => setProfileModalOpen(false)}>
                    <X size={14} />
                  </button>
                </div>
                <form
                  onSubmit={handleSaveProfile}
                  style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 12 }}
                >
                  <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', lineHeight: 1.45 }}>
                    O Equinox já combina seus repos, IAs conectadas e resultados da Arena. Ajuste o que quiser aqui para calibrar o <strong>Match %</strong>, a <strong>Dupla Local</strong>, o guia <strong>Qual IA usar</strong> e o Shared Brain.
                  </div>

                  <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 10 }}>
                    <div>
                      <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                        Seu papel principal
                      </label>
                      <select className="eq-input" value={pRole} onChange={(e) => setPRole(e.target.value)}>
                        {PROFILE_ROLES.map((r) => (
                          <option key={r.id} value={r.id}>{r.label}</option>
                        ))}
                      </select>
                    </div>
                    <div>
                      <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                        Idioma preferido
                      </label>
                      <select className="eq-input" value={pLang} onChange={(e) => setPLang(e.target.value)}>
                        <option value="pt">Português (Brasil)</option>
                        <option value="en">English</option>
                        <option value="bilingual">Bilíngue (PT + EN)</option>
                      </select>
                    </div>
                  </div>

                  <div>
                    <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                      Prioridade número 1 na GPU local
                    </label>
                    <select className="eq-input" value={pPriority} onChange={(e) => setPPriority(e.target.value)}>
                      {PROFILE_PRIORITIES.map((p) => (
                        <option key={p.id} value={p.id}>{p.label}</option>
                      ))}
                    </select>
                  </div>

                  <div>
                    <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                      Carga simultânea no PC
                    </label>
                    <select className="eq-input" value={pMultitask} onChange={(e) => setPMultitask(e.target.value)}>
                      {PROFILE_MULTITASK.map((m) => (
                        <option key={m.id} value={m.id}>{m.label}</option>
                      ))}
                    </select>
                  </div>

                  <div>
                    <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 6 }}>
                      Stacks que você mais usa (até 8 — deixe vazio para auto-detectar)
                    </label>
                    <div style={{ display: 'flex', gap: 5, flexWrap: 'wrap' }}>
                      {STACK_CHIPS.map((st) => {
                        const on = pStacks.includes(st);
                        return (
                          <button
                            key={st}
                            type="button"
                            className={`eq-btn sm ${on ? 'primary' : 'soft'}`}
                            style={{ fontSize: 11, padding: '3px 8px' }}
                            onClick={() => toggleStackChip(st)}
                          >
                            {on && <Check size={10} />}
                            {st}
                          </button>
                        );
                      })}
                    </div>
                  </div>

                  <div>
                    <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                      Foco ou contexto extra (opcional — vai para o Shared Brain)
                    </label>
                    <input
                      className="eq-input"
                      placeholder="Ex: SaaS TypeScript/Supabase + jogo 3D, foco em micro-fatias rápidas"
                      value={pFocusNote}
                      onChange={(e) => setPFocusNote(e.target.value)}
                    />
                  </div>

                  <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
                    <button type="button" className="eq-btn soft" onClick={() => setProfileModalOpen(false)}>
                      Cancelar
                    </button>
                    <button type="submit" className="eq-btn primary" disabled={busy === 'save_profile'}>
                      <UserCheck size={12} /> {busy === 'save_profile' ? 'Calibrando…' : 'Salvar & calibrar'}
                    </button>
                  </div>
                </form>
          </Overlay>
        </>
      )}
    </div>
  );
}
