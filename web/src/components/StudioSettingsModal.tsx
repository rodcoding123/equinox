import { lazy, MutableRefObject, Suspense, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  BookOpen,
  Brain,
  Check,
  ChevronDown,
  ChevronRight,
  Copy,
  Cpu,
  Pin,
  Plug,
  RefreshCw,
  ShieldCheck,
  Smartphone,
  Sparkles,
  Trash2,
  X,
} from 'lucide-react';
import {
  AdaptiveDashboard,
  api,
  LiveTopologySnapshot,
  MemoryItem,
  RemoteStatus,
  SetupStatus,
  SsotRule,
  TelemetryConfigView,
  TelemetryPreviewResponse,
} from '../api';
import type { ShowToastFn } from '../App';
import { getCached, invalidateCachedPrefix } from '../cache';
import { useLocale } from '../i18n';
import {
  beginDualLaneRequest,
  buildProjectCheckoutLabelMap,
  classifyEndpointToBackend,
  createDualLaneWatermark,
  DualLaneWatermark,
  endpointsEqualCaseSensitivePath,
  formatInstallJobFeedback,
  hasEndpointControlChars,
  isLoopbackEndpointUrl,
  isProviderQuotaExhausted,
  normalizeRepoKey,
  ProjectScope,
  qrSvgToDataUri,
  reconcileDualLaneResponse,
  resolveProviderQuotaSnapshot,
  shouldResetRemoteConsent,
} from '../selectors';
import { Overlay } from './Overlay';

const LocalModelExplorer = lazy(() =>
  import('./LocalModelExplorer').then((m) => ({ default: m.LocalModelExplorer }))
);

// C11-M02: Module-level fallback watermark when StudioSettingsModal is mounted without a hoisted ref
const fallbackDualLaneWatermarkRef: MutableRefObject<DualLaneWatermark> = {
  current: createDualLaneWatermark(),
};

export type SettingsTab = 'connections' | 'local' | 'memory' | 'rules' | 'remote' | 'privacy';

interface Props {
  initialTab: SettingsTab;
  setup: SetupStatus | null;
  projectScope?: ProjectScope | null;
  availableProjects?: Array<ProjectScope & { label?: string }>;
  dualLaneWatermarkRef?: MutableRefObject<DualLaneWatermark>;
  getSetupDaemonState?: () => {
    retiredInstanceIds: ReadonlySet<string>;
    activeInstanceId: string | null;
  };
  onClose: () => void;
  onRefresh: () => void;
  onToast: ShowToastFn;
}

const MEM_PAGE_SIZE = 25;

export function StudioSettingsModal({
  initialTab,
  setup,
  projectScope,
  availableProjects = [],
  dualLaneWatermarkRef,
  getSetupDaemonState,
  onClose,
  onRefresh,
  onToast,
}: Props) {
  const { t, tn, locale } = useLocale();
  const [tab, setTab] = useState<SettingsTab>(initialTab);
  const [busy, setBusy] = useState<string | null>(null);

  // R2-P1-06 + R3-P1-04: Stable checkout identity remembered in a ref across Agora refreshes so
  // even if a selected checkout temporarily disappears from live projects, its exact `{scope, repo_key}`
  // is preserved intact and NEVER degraded to a bare scope!
  const knownProjectOptionsRef = useRef<
    Map<string, { optionValue: string; key: string; scope: string; repoKey?: string; label: string }>
  >(new Map());

  const projectScopeOptions = useMemo(() => {
    const dedup = new Map<string, ProjectScope>();
    for (const p of [...(projectScope ? [projectScope] : []), ...availableProjects]) {
      const k = p.key || normalizeRepoKey(p.repoPath) || p.name;
      if (!dedup.has(k)) dedup.set(k, { key: k, name: p.name, repoPath: p.repoPath ?? null });
    }
    const list = Array.from(dedup.values());
    const labelMap = buildProjectCheckoutLabelMap(list);
    const liveOpts = list.map((p) => {
      const opt = {
        optionValue: `proj:${p.key}`,
        key: p.key,
        scope: p.name,
        repoKey: p.repoPath || undefined,
        label: labelMap.get(p.key) ?? p.name,
      };
      knownProjectOptionsRef.current.set(opt.optionValue, opt);
      return opt;
    });
    return liveOpts;
  }, [projectScope, availableProjects]);

  const initialProjOption = projectScope
    ? `proj:${projectScope.key || normalizeRepoKey(projectScope.repoPath) || projectScope.name}`
    : null;

  const [memories, setMemories] = useState<MemoryItem[]>([]);
  const [memTotalAll, setMemTotalAll] = useState<number | null>(null);
  const [memTotalMatching, setMemTotalMatching] = useState<number | null>(null);
  const [memHasMore, setMemHasMore] = useState(false);
  const [memLoading, setMemLoading] = useState(false);
  const [memLoadingMore, setMemLoadingMore] = useState(false);
  const [memError, setMemError] = useState<string | null>(null);
  const [pinningIds, setPinningIds] = useState<Set<string>>(() => new Set());
  const [memQuery, setMemQuery] = useState('');
  const [memScopeFilter, setMemScopeFilter] = useState<string>(() => initialProjOption ?? 'all');
  const [memKindFilter, setMemKindFilter] = useState<'all' | 'pinned' | 'decision' | 'lesson' | 'handoff'>('all');
  const [expandedMemId, setExpandedMemId] = useState<string | null>(null);
  const [newMemTitle, setNewMemTitle] = useState('');
  const [newMemBody, setNewMemBody] = useState('');
  const [newMemScope, setNewMemScope] = useState<string>(() => initialProjOption ?? 'global');

  const resolveOptionToApi = useCallback(
    (optVal: string): { scope?: string; repo_key?: string } => {
      if (optVal === 'all') return {};
      if (optVal === 'global') return { scope: 'global' };
      const hit =
        projectScopeOptions.find((o) => o.optionValue === optVal) ??
        knownProjectOptionsRef.current.get(optVal);
      if (hit) return { scope: hit.scope, repo_key: hit.repoKey };
      return { scope: optVal.replace(/^proj:/, '') };
    },
    [projectScopeOptions]
  );

  // Track both latest UI filters AND the filter key of the currently rendered rows (R2-P1-07!)
  const memFilterRef = useRef({ query: memQuery, scope: memScopeFilter, kind: memKindFilter });
  memFilterRef.current = { query: memQuery, scope: memScopeFilter, kind: memKindFilter };
  const loadedFilterKeyRef = useRef<string>('');
  const memCountRef = useRef(0);
  memCountRef.current = memories.length;

  const [rules, setRules] = useState<SsotRule[]>([]);
  const [newRuleTitle, setNewRuleTitle] = useState('');
  const [newRuleContent, setNewRuleContent] = useState('');

  const [remote, setRemote] = useState<RemoteStatus | null>(null);
  const [remoteLoading, setRemoteLoading] = useState(false);

  // Glass-Box Privacy, Empirical Benchmark & Beta Diagnostics state
  const [telemCfg, setTelemCfg] = useState<TelemetryConfigView | null>(null);
  const [telemPreview, setTelemPreview] = useState<TelemetryPreviewResponse | null>(null);
  const [telemLastSent, setTelemLastSent] = useState<{
    exists: boolean;
    payload_bytes?: number;
    payload: Record<string, unknown> | null;
  } | null>(null);
  const [telemViewMode, setTelemViewMode] = useState<'none' | 'preview' | 'last'>('none');
  const [telemLoading, setTelemLoading] = useState(false);
  const [telemSending, setTelemSending] = useState(false);

  const loadTelemetryTab = useCallback(async () => {
    setTelemLoading(true);
    try {
      const cfg = await api.telemetryConfig();
      setTelemCfg(cfg);
    } catch {
      /* ignore transient */
    } finally {
      setTelemLoading(false);
    }
  }, []);

  useEffect(() => {
    if (tab === 'privacy') {
      void loadTelemetryTab();
    }
  }, [tab, loadTelemetryTab]);
  const [remoteMutating, setRemoteMutating] = useState(false);
  const [remoteError, setRemoteError] = useState<string | null>(null);
  const remoteSeqRef = useRef(0);
  const remoteInFlightRef = useRef(0);
  const memSeqRef = useRef(0);

  // P0/P1 + M-11 + M-07 Magnitude & Dual-Lane inline settings state (supports ALL backends, inherited routing, remote opt-in & dirty-draft guard)
  type CoderBackendChoice = 'same' | 'ollama' | 'magnitude' | 'llama-server' | 'lm-studio' | 'custom';
  const [dualOpen, setDualOpen] = useState(false);
  const [coderBackend, setCoderBackend] = useState<CoderBackendChoice>('same');
  const [coderModelInput, setCoderModelInput] = useState('');
  const [coderEndpointInput, setCoderEndpointInput] = useState('');
  const [allowRemoteEndpoint, setAllowRemoteEndpoint] = useState(false);
  const [dualDirty, setDualDirty] = useState(false);
  const radioRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const dualPanelRef = useRef<HTMLDivElement | null>(null);
  const cachedAdaptive = getCached<AdaptiveDashboard>('adaptive');
  const cachedTopology = getCached<LiveTopologySnapshot>('topology');

  useEffect(() => {
    if (dualOpen) {
      requestAnimationFrame(() => {
        dualPanelRef.current?.scrollIntoView({ behavior: 'smooth', block: 'nearest' });
      });
    }
  }, [dualOpen]);

  const installRunning = setup?.install_job?.state === 'running';
  const dualMutating = busy === 'dual_lane' || installRunning;
  const watermarkRef = dualLaneWatermarkRef ?? fallbackDualLaneWatermarkRef;
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    setTab(initialTab);
  }, [initialTab]);

  function deriveBackendFromSetup(s: SetupStatus): CoderBackendChoice {
    const b = s.coder_backend?.trim().toLowerCase();
    if (b === 'magnitude' || b === 'ollama' || b === 'llama-server' || b === 'lm-studio' || b === 'custom') {
      return b;
    }
    const fromCoderEp = classifyEndpointToBackend(s.coder_endpoint);
    if (fromCoderEp) return fromCoderEp;
    // M-07: Model-only coder configurations inherit the CONFIGURED primary endpoint (NOT runtime fallback `active_local_endpoint`)!
    if (s.coder_model) {
      return classifyEndpointToBackend(s.configured_local_endpoint || s.active_local_endpoint) ?? 'ollama';
    }
    return 'same';
  }

  // Track whether this coder lane originally inherited primary endpoint (`coder_endpoint == null && coder_backend == null`)
  const isOriginallyInherited = Boolean(
    setup?.coder_model && !setup.coder_endpoint?.trim() && !setup.coder_backend?.trim()
  );

  // M-11 + M-07: Never overwrite unsaved user edits on background setup refresh, and preserve inherited primary endpoints!
  useEffect(() => {
    if (!setup || dualDirty) return;
    const derivedBackend = deriveBackendFromSetup(setup);
    const effectiveEp =
      setup.coder_endpoint?.trim() ||
      (setup.coder_model ? (setup.configured_local_endpoint || setup.active_local_endpoint || '').trim() : '');
    setCoderBackend(derivedBackend);
    setCoderModelInput(setup.coder_model ?? '');
    setCoderEndpointInput(effectiveEp);
    setAllowRemoteEndpoint(Boolean(effectiveEp) && !isLoopbackEndpointUrl(effectiveEp));
  }, [
    setup?.coder_backend,
    setup?.coder_endpoint,
    setup?.coder_model,
    setup?.configured_local_endpoint,
    setup?.active_local_endpoint,
    dualDirty,
  ]);

  function defaultEndpointForBackend(b: CoderBackendChoice): string {
    switch (b) {
      case 'magnitude':
        return 'http://127.0.0.1:10100/inference/v1';
      case 'ollama':
        return 'http://127.0.0.1:11434/v1';
      case 'llama-server':
        return 'http://127.0.0.1:8080/v1';
      case 'lm-studio':
        return 'http://127.0.0.1:1234/v1';
      default:
        return '';
    }
  }

  function deriveOriginFromEndpoint(ep?: string | null, fallback = 'http://127.0.0.1:10100'): { url: string; label: string } {
    const raw = ep?.trim();
    if (raw) {
      try {
        const parsed = new URL(raw);
        if (parsed.protocol === 'http:' || parsed.protocol === 'https:') {
          const isLoopback = parsed.hostname === '127.0.0.1' || parsed.hostname === 'localhost' || parsed.hostname === '[::1]';
          const label = isLoopback && parsed.port ? `:${parsed.port}` : parsed.host;
          return { url: parsed.origin, label };
        }
      } catch {
        // fall through to safe loopback fallback
      }
    }
    return { url: fallback, label: ':10100' };
  }

  const isWindowsClient = typeof navigator !== 'undefined' && /win/i.test(navigator.userAgent);
  void isWindowsClient;
  void deriveOriginFromEndpoint;

  async function handleStartMagnitude() {
    if (busy === 'start_magnitude') return;
    setBusy('start_magnitude');
    try {
      const res = await api.setupStartMagnitude();
      onToast(
        res.message ||
          t('Magnitude iniciado em http://127.0.0.1:10100.', 'Magnitude started at http://127.0.0.1:10100.')
      );
      invalidateCachedPrefix('setup:');
      invalidateCachedPrefix('models:');
      invalidateCachedPrefix('topology');
      onRefresh();
    } catch (err) {
      onToast(
        err instanceof Error
          ? err.message
          : t('Não foi possível iniciar o Magnitude agora.', 'Could not start Magnitude right now.')
      );
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }

  const friendlyCoderModel = useMemo(() => {
    const raw = setup?.coder_model || setup?.active_local_model || '';
    if (!raw) return '';
    return setup?.magnitude_model_labels?.[raw] || raw;
  }, [setup?.coder_model, setup?.active_local_model, setup?.magnitude_model_labels]);

  function handleSelectCoderBackend(next: CoderBackendChoice) {
    const changed = next !== coderBackend;
    setCoderBackend(next);
    setDualDirty(true);
    if (next === 'same') {
      return;
    }
    // C2-M09: Only reset the endpoint to a preset default when switching to a DIFFERENT backend!
    // Preserves non-default loopback/HTTPS endpoints loaded from setup until explicitly edited.
    const defaultEp = defaultEndpointForBackend(next);
    if (changed) {
      setCoderEndpointInput(defaultEp);
      setAllowRemoteEndpoint(false);
    } else if (!coderEndpointInput.trim() && defaultEp) {
      setCoderEndpointInput(defaultEp);
    }
    const cur = coderModelInput.trim();
    const looksOllamaTag = cur.includes(':');
    const ollamaList = setup?.ollama_models ?? [];
    const magList = setup?.magnitude_models ?? [];
    if (next === 'magnitude') {
      // M-11: Reset incompatible Ollama `:tag` when switching to Magnitude!
      if (!cur || looksOllamaTag) {
        setCoderModelInput(magList[0] || 'qwen3-coder-30b-a3b');
      }
    } else if (next === 'ollama') {
      if (!cur || (cur.startsWith('qwen3-') && !looksOllamaTag && !ollamaList.includes(cur))) {
        setCoderModelInput(ollamaList[0] || '');
      }
    }
  }

  async function handleSaveDualLane() {
    if (dualMutating) return;
    // C12-L01: Reject boundary/embedded control characters on raw untrimmed input BEFORE `.trim()`!
    if (coderBackend !== 'same' && hasEndpointControlChars(coderEndpointInput)) {
      onToast(
        t(
          'Endpoint contém caracteres de controle inválidos (remova tabulações ou quebras de linha).',
          'Endpoint contains invalid control characters (remove tabs or control bytes).'
        )
      );
      return;
    }
    const defaultEp = defaultEndpointForBackend(coderBackend);
    const chosenEp = coderEndpointInput.trim() || defaultEp;
    const isRemoteEp = Boolean(chosenEp) && !isLoopbackEndpointUrl(chosenEp);
    if (coderBackend === 'custom' && !chosenEp) {
      onToast(
        t(
          'Informe um endpoint HTTP/HTTPS válido para o backend Custom.',
          'Enter a valid HTTP/HTTPS endpoint for the Custom backend.'
        )
      );
      return;
    }
    if (coderBackend === 'custom' && isRemoteEp && !allowRemoteEndpoint) {
      onToast(
        t(
          'Marque a confirmação de endpoint HTTPS remoto antes de salvar.',
          'Confirm the remote HTTPS endpoint opt-in before saving.'
        )
      );
      return;
    }
    setBusy('dual_lane');
    // C11-M02 + C12-M02: Register request sequence in the App-scoped watermark AND capture submit
    // daemon identity BEFORE awaiting network so modal remounts and independent setup daemon
    // retirements deterministically suppress ALL stale post-response effects!
    const submitInst =
      getSetupDaemonState?.().activeInstanceId ?? watermarkRef.current.instanceId;
    const started = beginDualLaneRequest(watermarkRef.current);
    watermarkRef.current = started.next;
    const reqSeq = started.requestSeq;
    try {
      const configuredPrimaryEp = (setup?.configured_local_endpoint || setup?.active_local_endpoint || '').trim();
      const keptInheritedRouting =
        isOriginallyInherited &&
        coderBackend === deriveBackendFromSetup(setup!) &&
        endpointsEqualCaseSensitivePath(chosenEp, configuredPrimaryEp);
      let res: Awaited<ReturnType<typeof api.setupDualLane>>;
      let toastMessage = '';
      if (coderBackend === 'same') {
        res = await api.setupDualLane({ clear_coder_lane: true });
        toastMessage = t(
          'Faixa única restaurada (mesmo modelo para tudo).',
          'Single-lane restored (same model for all roles).'
        );
      } else if (keptInheritedRouting) {
        // M-07: Submit explicit `coder_model` (including `""` when clearing!) so inherited primary
        // routing is preserved AND clearing the model override is honored by the backend!
        const chosenModel = coderModelInput.trim();
        res = await api.setupDualLane({
          coder_model: chosenModel,
        });
        toastMessage = t(
          `Modelo da faixa Coder salvo (${chosenModel || 'padrão'}, herdando o endpoint principal).`,
          `Coder lane model saved (${chosenModel || 'default'}, inheriting primary endpoint).`
        );
      } else if (coderBackend === 'magnitude') {
        const chosenModel =
          coderModelInput.trim() ||
          setup?.magnitude_models?.[0] ||
          'qwen3-coder-30b-a3b';
        res = await api.setupDualLane({
          coder_backend: 'magnitude',
          coder_endpoint: chosenEp,
          coder_model: chosenModel,
        });
        const recMag = reconcileDualLaneResponse(
          watermarkRef.current,
          reqSeq,
          res,
          'magnitude',
          getSetupDaemonState?.()
        );
        watermarkRef.current = recMag.next;
        if (!recMag.applyUiSideEffects) return;
        toastMessage = formatInstallJobFeedback(
          {
            state: 'done',
            percent: 100,
            step: '',
            message: '',
            outcome_code: recMag.outcome,
            model_name: chosenModel,
            backend: 'magnitude',
          },
          locale
        );
        if (toastMessage) onToast(toastMessage);
        if (mountedRef.current) {
          setDualDirty(false);
          setDualOpen(false);
        }
        invalidateCachedPrefix('setup:');
        invalidateCachedPrefix('models:');
        invalidateCachedPrefix('arena');
        invalidateCachedPrefix('topology');
        window.dispatchEvent(new CustomEvent('equinox:setup-done', { detail: { dual_lane: true } }));
        onRefresh();
        return;
      } else if (coderBackend === 'ollama') {
        const chosenModel = coderModelInput.trim();
        res = await api.setupDualLane({
          coder_backend: 'ollama',
          coder_endpoint: chosenEp,
          coder_model: chosenModel,
        });
        toastMessage = t(
          `Configuração da faixa Coder salva (Ollama · ${chosenModel || 'padrão'}).`,
          `Coder lane configuration saved (Ollama · ${chosenModel || 'default'}).`
        );
      } else {
        const chosenModel = coderModelInput.trim();
        res = await api.setupDualLane({
          coder_backend: coderBackend,
          coder_endpoint: chosenEp || undefined,
          coder_model: chosenModel,
          allow_remote_endpoint: coderBackend === 'custom' && isRemoteEp && allowRemoteEndpoint,
        });
        toastMessage = t(
          `Configuração da faixa Coder salva (${coderBackend}${chosenModel ? ` · ${chosenModel}` : ''}).`,
          `Coder lane configuration saved (${coderBackend}${chosenModel ? ` · ${chosenModel}` : ''}).`
        );
      }
      const reconciled = reconcileDualLaneResponse(
        watermarkRef.current,
        reqSeq,
        res,
        coderBackend,
        getSetupDaemonState?.()
      );
      watermarkRef.current = reconciled.next;
      if (!reconciled.applyUiSideEffects) {
        return;
      }
      if (toastMessage) onToast(toastMessage);
      if (mountedRef.current) {
        setDualDirty(false);
        setDualOpen(false);
      }
      invalidateCachedPrefix('setup:');
      invalidateCachedPrefix('models:');
      invalidateCachedPrefix('arena');
      invalidateCachedPrefix('topology');
      window.dispatchEvent(new CustomEvent('equinox:setup-done', { detail: { dual_lane: true } }));
      onRefresh();
    } catch (err) {
      const retiredAfterSubmit =
        Boolean(submitInst) && Boolean(getSetupDaemonState?.().retiredInstanceIds.has(submitInst!));
      if (!retiredAfterSubmit && reqSeq === watermarkRef.current.latestRequestSeq) {
        onToast(err instanceof Error ? err.message : t('Falha ao salvar Dual-Lane.', 'Failed to save Dual-Lane.'));
      }
    } finally {
      if (mountedRef.current) {
        setBusy(null);
      }
    }
  }

  // P1-12 + P1-13 + R2-P1-07/08 + R3-P1-05 + R3-P2-03:
  // - Immediately clears stale rows on non-append filter replacement so failed filter B NEVER shows project A's actionable rows.
  // - Supports preserving windows > 200 items across multi-page fetches on Pin/Unpin/Delete reconciliation.
  const loadMemoriesPage = useCallback(
    async (opts: {
      offset: number;
      append: boolean;
      targetCount?: number;
      clearOnStart?: boolean;
      query: string;
      scope: string;
      kind: typeof memKindFilter;
    }) => {
      const filterKey = `${opts.query.trim()}|${opts.scope}|${opts.kind}`;
      if (opts.append && loadedFilterKeyRef.current !== filterKey) return;
      const seq = ++memSeqRef.current;
      if (opts.append) {
        setMemLoadingMore(true);
      } else {
        setMemLoading(true);
        setMemHasMore(false);
        if (opts.clearOnStart !== false) {
          setMemories([]);
          setMemTotalMatching(null);
        }
      }
      setMemError(null);
      const apiScope = resolveOptionToApi(opts.scope);
      try {
        if (!opts.append && (opts.targetCount ?? MEM_PAGE_SIZE) > 200) {
          const want = opts.targetCount!;
          const accumulated: MemoryItem[] = [];
          const seen = new Set<string>();
          let curOffset = 0;
          let lastTotalAll: number | undefined;
          let lastTotalMatch: number | undefined;
          let lastHasMore = false;
          while (accumulated.length < want) {
            const chunkLimit = Math.min(200, want - accumulated.length);
            const res = await api.brainList({
              q: opts.query.trim() || undefined,
              scope: apiScope.scope,
              repo_key: apiScope.repo_key,
              kind: opts.kind !== 'all' && opts.kind !== 'pinned' ? opts.kind : undefined,
              pinned: opts.kind === 'pinned' ? true : undefined,
              limit: chunkLimit,
              offset: curOffset,
            });
            if (!mountedRef.current || seq !== memSeqRef.current) return;
            for (const item of res.items) {
              if (!seen.has(item.id)) {
                seen.add(item.id);
                accumulated.push(item);
              }
            }
            if (typeof res.total_all === 'number') lastTotalAll = res.total_all;
            if (typeof res.total_matching === 'number') lastTotalMatch = res.total_matching;
            lastHasMore = Boolean(res.has_more);
            if (!lastHasMore || res.items.length === 0) break;
            curOffset += res.items.length;
          }
          loadedFilterKeyRef.current = filterKey;
          setMemories(accumulated);
          if (typeof lastTotalAll === 'number') setMemTotalAll(lastTotalAll);
          if (typeof lastTotalMatch === 'number') setMemTotalMatching(lastTotalMatch);
          setMemHasMore(lastHasMore);
        } else {
          const res = await api.brainList({
            q: opts.query.trim() || undefined,
            scope: apiScope.scope,
            repo_key: apiScope.repo_key,
            kind: opts.kind !== 'all' && opts.kind !== 'pinned' ? opts.kind : undefined,
            pinned: opts.kind === 'pinned' ? true : undefined,
            limit: Math.min(200, opts.targetCount ?? MEM_PAGE_SIZE),
            offset: opts.offset,
          });
          if (!mountedRef.current || seq !== memSeqRef.current) return;
          loadedFilterKeyRef.current = filterKey;
          setMemories((prev) => {
            if (!opts.append) return res.items;
            const seen = new Set(prev.map((x) => x.id));
            return [...prev, ...res.items.filter((x) => !seen.has(x.id))];
          });
          if (typeof res.total_all === 'number') setMemTotalAll(res.total_all);
          if (typeof res.total_matching === 'number') setMemTotalMatching(res.total_matching);
          setMemHasMore(Boolean(res.has_more));
        }
      } catch (err) {
        if (!mountedRef.current || seq !== memSeqRef.current) return;
        if (!opts.append) {
          setMemories([]);
          setMemTotalMatching(null);
          setMemHasMore(false);
        }
        setMemError(
          err instanceof Error
            ? err.message
            : t('Não foi possível carregar as notas agora.', 'Could not load notes right now.')
        );
      } finally {
        if (mountedRef.current && seq === memSeqRef.current) {
          setMemLoading(false);
          setMemLoadingMore(false);
        }
      }
    },
    [resolveOptionToApi, t]
  );

  useEffect(() => {
    if (tab === 'memory') {
      // R3-P1-05 + R4: Synchronously invalidate any in-flight request BEFORE the debounce window
      // so a delayed filter-A response can NEVER restore actionable rows while filter B is active!
      memSeqRef.current += 1;
      loadedFilterKeyRef.current = '';
      setMemLoading(true);
      setMemLoadingMore(false);
      setMemHasMore(false);
      setMemError(null);
      setMemories([]);
      setMemTotalMatching(null);
      const timer = window.setTimeout(() => {
        void loadMemoriesPage({
          offset: 0,
          append: false,
          clearOnStart: true,
          query: memQuery,
          scope: memScopeFilter,
          kind: memKindFilter,
        });
      }, memQuery.trim() ? 180 : 0);
      return () => {
        window.clearTimeout(timer);
        memSeqRef.current += 1;
      };
    } else if (tab === 'rules') {
      api.rulesList().then((r) => setRules(r.rules)).catch(() => {});
    } else if (tab === 'remote') {
      const seq = ++remoteSeqRef.current;
      setRemoteLoading(true);
      setRemoteError(null);
      api
        .remoteStatus()
        .then((res) => {
          if (seq !== remoteSeqRef.current) return;
          setRemote(res);
          setRemoteError(null);
        })
        .catch((err) => {
          if (seq !== remoteSeqRef.current) return;
          setRemoteError(err instanceof Error ? err.message : t('Falha ao carregar acesso remoto.', 'Failed to load phone access.'));
        })
        .finally(() => {
          if (seq === remoteSeqRef.current) setRemoteLoading(false);
        });
    }
  }, [tab, memQuery, memScopeFilter, memKindFilter]);

  async function handleConnect(p: 'claude' | 'codex' | 'gemini') {
    setBusy(p);
    try {
      const r = await api.setupConnect(p);
      onToast(r.message);
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao conectar.', 'Could not connect.'));
    } finally {
      setBusy(null);
    }
  }

  async function handleTerseMode(nextMode: 'off' | 'direct' | 'ultra') {
    const prevMode = (setup?.terse_mode ?? 'direct') as 'off' | 'direct' | 'ultra';
    await api.setupTerseMode(nextMode);
    onRefresh();
    onToast(
      t(
        'Atualizado em CLAUDE.md, AGENTS.md e GEMINI.md.',
        'Updated CLAUDE.md, AGENTS.md, and GEMINI.md.'
      ),
      nextMode !== 'off'
        ? {
            label: t('Desfazer', 'Undo'),
            onClick: async () => {
              await api.setupTerseMode(prevMode === nextMode ? 'off' : prevMode);
              onRefresh();
              onToast(t('Estilo de resposta restaurado.', 'Reply style restored.'));
            },
          }
        : undefined
    );
  }

  const qrImgSrc = useMemo(() => qrSvgToDataUri(remote?.qr_svg), [remote?.qr_svg]);

  const cliCheatsheet = t(
    `# Comandos diretos no terminal (sem carregar ferramentas extras):
equinox context --scope meu-projeto
equinox map .                    # mapa do repositório
equinox symbol compute_ --repo . # pula direto para arquivo:linha
equinox wiki . --gpu             # compila notas do projeto na GPU ($0)
equinox review . --engine local  # revisão rápida em 3 pontos
equinox filter -- git status`,
    `# Direct terminal commands (no extra tool schemas loaded):
equinox context --scope my-project
equinox map .                    # repository map
equinox symbol compute_ --repo . # jump straight to file:line
equinox wiki . --gpu             # compile project notes on local GPU ($0)
equinox review . --engine local  # quick 3-bullet review
equinox filter -- git status`
  );

  return (
    <Overlay
      open={true}
      onClose={onClose}
      variant="modal-wide"
      ariaLabel={t('Ajustes do Equinox', 'Equinox Settings')}
    >
      <div className="st-drawer-head">
        <h3 className="st-drawer-title">{t('Ajustes do Equinox', 'Equinox Settings')}</h3>
        <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={onClose}>
          <X size={14} />
        </button>
      </div>

      <div className="st-prefs-grid">
        <aside className="st-prefs-rail">
          {(
            [
              ['connections', t('Suas IAs e economia', 'Your AIs & saving'), Plug],
              ['local', t('GPU local', 'Local GPU'), Cpu],
              ['memory', t('Memória', 'Memory'), Brain],
              ['rules', t('Regras', 'Rules'), BookOpen],
              ['remote', t('Celular', 'Phone'), Smartphone],
              ['privacy', t('Privacidade & Beta', 'Privacy & Beta'), ShieldCheck],
            ] as const
          ).map(([id, label, Icon]) => (
            <button
              key={id}
              className={`st-prefs-tab ${tab === id ? 'active' : ''}`}
              onClick={() => setTab(id)}
            >
              <Icon size={14} /> {label}
            </button>
          ))}
        </aside>

        <div className="st-prefs-content">
          {/* TAB 1: YOUR AIs & SAVING */}
          {tab === 'connections' && (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 16 }}>
              <div className="st-panel">
                {(
                  [
                    ['claude', 'Claude Code', setup?.claude_connected],
                    ['codex', 'Codex', setup?.codex_connected],
                    ['gemini', 'Antigravity', setup?.gemini_connected],
                  ] as const
                ).map(([id, label, connected]) => {
                  const qSnap = connected ? resolveProviderQuotaSnapshot(id, cachedAdaptive, cachedTopology) : null;
                  const pct = qSnap?.usedPct ?? null;
                  const isOut = isProviderQuotaExhausted(qSnap);
                  const isHot = Boolean(qSnap && !qSnap.isEstimate && pct !== null && pct >= 80 && !isOut);
                  const resetLabel = qSnap?.resetCountdown || qSnap?.resetDayPt;
                  return (
                    <div key={id} className="st-row">
                      <div className="st-row-left">
                        <span className={`eq-dot ${!connected ? 'gray' : isOut ? 'red' : isHot ? 'amber' : 'green'}`} />
                        <div>
                          <div className="st-row-title">{label}</div>
                          {connected && pct !== null && (
                            <div
                              className="st-row-sub"
                              style={{
                                color: isOut ? 'var(--eq-fail)' : isHot ? 'var(--eq-need)' : 'var(--eq-ink-3)',
                                fontVariantNumeric: 'tabular-nums',
                              }}
                            >
                              {isOut
                                ? t(
                                    `${pct}% da cota semanal usada${resetLabel ? ` · renova ${resetLabel}` : ''}`,
                                    `${pct}% weekly quota used${resetLabel ? ` · resets ${resetLabel}` : ''}`
                                  )
                                : t(
                                    `${qSnap?.isEstimate ? '~' : ''}${pct}% usado (${Math.max(0, 100 - pct)}% livre)${resetLabel ? ` · renova ${resetLabel}` : ''}`,
                                    `${qSnap?.isEstimate ? '~' : ''}${pct}% used (${Math.max(0, 100 - pct)}% left)${resetLabel ? ` · resets ${resetLabel}` : ''}`
                                  )}
                            </div>
                          )}
                        </div>
                      </div>
                      <button
                        className={`eq-btn sm ${connected ? 'soft' : 'primary'}`}
                        disabled={busy === id}
                        onClick={() => handleConnect(id)}
                      >
                        {connected ? (
                          <>
                            <Check size={12} /> {t('Conectado', 'Connected')}
                          </>
                        ) : (
                          t('Conectar', 'Connect')
                        )}
                      </button>
                    </div>
                  );
                })}
              </div>

              <div className="st-panel">
                <div className="st-row">
                  <div>
                    <div className="st-row-title">
                      {t('Usar sua GPU em tarefas simples automaticamente', 'Route small tasks to your GPU automatically')}
                    </div>
                    <div className="st-row-sub">
                      {t(
                        'Envia testes pequenos e filtros de terminal para o seu computador sem gastar cota.',
                        'Sends small tests and terminal filtering to your computer so paid quota lasts longer.'
                      )}
                    </div>
                  </div>
                  <button
                    type="button"
                    role="switch"
                    aria-checked={Boolean(setup?.enforce_hooks)}
                    className={`eq-switch ${setup?.enforce_hooks ? 'on' : ''}`}
                    aria-label={t('Roteamento automático', 'Automatic routing')}
                    onClick={async () => {
                      try {
                        const r = await api.setupHooks(!(setup?.enforce_hooks ?? true));
                        onToast(r.message);
                        onRefresh();
                      } catch (err) {
                        onToast(err instanceof Error ? err.message : t('Erro ao atualizar roteamento.', 'Failed to update routing.'));
                      }
                    }}
                  />
                </div>

                <div className="st-row">
                  <div>
                    <div className="st-row-title">{t('Quanto priorizar sua GPU local', 'How much to use your local GPU')}</div>
                    <div className="st-row-sub">
                      {t(
                        'Equilibrado envia só tarefas pequenas; Máximo tenta aproveitar sua GPU com mais frequência.',
                        'Balanced sends only small edits; Maximum tries your local GPU more often.'
                      )}
                    </div>
                  </div>
                  <div className="eq-seg">
                    {(['balanced', 'maximum'] as const).map((m) => (
                      <button
                        key={m}
                        className={`eq-seg-btn ${setup?.offload_mode === m ? 'active' : ''}`}
                        onClick={async () => {
                          await api.setupOffloadMode(m);
                          onToast(
                            m === 'balanced'
                              ? t('Modo Equilibrado ativado.', 'Balanced GPU mode enabled.')
                              : t('Modo Máximo ativado.', 'Maximum GPU mode enabled.')
                          );
                          onRefresh();
                        }}
                      >
                        {m === 'balanced' ? t('Equilibrado', 'Balanced') : t('Máximo', 'Maximum')}
                      </button>
                    ))}
                  </div>
                </div>

                <div className="st-row">
                  <div>
                    <div className="st-row-title">{t('Respostas mais curtas', 'Shorter replies')}</div>
                    <div className="st-row-sub">
                      {t(
                        'Pede respostas mais objetivas em CLAUDE.md, AGENTS.md e GEMINI.md para reduzir gasto de saída.',
                        'Asks for concise replies in CLAUDE.md, AGENTS.md, and GEMINI.md to cut output token spend.'
                      )}
                    </div>
                  </div>
                  <div className="eq-seg">
                    {(
                      [
                        ['off', t('Normal', 'Normal')],
                        ['direct', t('Direto', 'Direct')],
                        ['ultra', t('Ultra', 'Ultra')],
                      ] as const
                    ).map(([m, lbl]) => (
                      <button
                        key={m}
                        className={`eq-seg-btn ${(setup?.terse_mode ?? 'direct') === m ? 'active' : ''}`}
                        onClick={() => handleTerseMode(m)}
                      >
                        {lbl}
                      </button>
                    ))}
                  </div>
                </div>

                <div className="st-row">
                  <div>
                    <div className="st-row-title">{t('Iniciar junto com o computador', 'Start when you sign in')}</div>
                    <div className="st-row-sub">
                      {t(
                        'Mantém o Equinox silencioso em segundo plano.',
                        'Keeps Equinox running quietly in the background.'
                      )}
                    </div>
                  </div>
                  <button
                    type="button"
                    role="switch"
                    aria-checked={Boolean(setup?.autostart_enabled)}
                    className={`eq-switch ${setup?.autostart_enabled ? 'on' : ''}`}
                    aria-label={t('Iniciar com o sistema', 'Start at login')}
                    onClick={async () => {
                      try {
                        const next = !(setup?.autostart_enabled ?? false);
                        await api.setupAutostart(next);
                        onToast(
                          next
                            ? t('Início automático ativado.', 'Start at login enabled.')
                            : t('Início automático desativado.', 'Start at login disabled.')
                        );
                        onRefresh();
                      } catch (err) {
                        onToast(err instanceof Error ? err.message : t('Erro ao atualizar início automático.', 'Failed to update login start.'));
                      }
                    }}
                  />
                </div>
              </div>

              <details className="eq-more">
                <summary>{t('Comandos de terminal (opcional)', 'Command-line cheat sheet (optional)')}</summary>
                <div className="eq-more-body" style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                  <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
                    <button
                      className="eq-btn ghost sm"
                      onClick={async () => {
                        try {
                          if (!navigator.clipboard?.writeText) throw new Error('blocked');
                          await navigator.clipboard.writeText(cliCheatsheet);
                          onToast(t('Comandos copiados.', 'Commands copied.'));
                        } catch {
                          onToast(t('Não foi possível copiar automaticamente.', 'Could not copy automatically.'));
                        }
                      }}
                    >
                      <Copy size={12} /> {t('Copiar', 'Copy')}
                    </button>
                  </div>
                  <pre className="eq-code-box" style={{ margin: 0 }}>{cliCheatsheet}</pre>
                </div>
              </details>
            </div>
          )}

          {/* TAB 2: LOCAL GPU (Apple-simple unified catalog first, advanced engines tucked below) */}
          {tab === 'local' && (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              <Suspense
                fallback={
                  <div style={{ display: 'flex', flexDirection: 'column', gap: 12, padding: 8 }}>
                    <div className="eq-skeleton" style={{ height: 56, borderRadius: 12 }} />
                    <div className="eq-skeleton" style={{ height: 220, borderRadius: 12 }} />
                  </div>
                }
              >
                <LocalModelExplorer setup={setup} onRefresh={onRefresh} onToast={onToast} />
              </Suspense>

              {/* Quiet collapsed disclosure for power-user engine status & Dual-Lane routing */}
              <div className="st-panel">
                <div
                  className="st-row clickable"
                  role="button"
                  tabIndex={0}
                  aria-expanded={dualOpen}
                  aria-controls="equinox-dual-lane-panel"
                  onClick={() => {
                    if (dualOpen) setDualDirty(false);
                    setDualOpen((v) => !v);
                  }}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' || e.key === ' ') {
                      e.preventDefault();
                      if (dualOpen) setDualDirty(false);
                      setDualOpen((v) => !v);
                    }
                  }}
                >
                  <div style={{ minWidth: 0 }}>
                    <div className="st-row-title" style={{ fontSize: 13 }}>
                      {t('Motores e roteamento avançado', 'Advanced engines & routing')}
                    </div>
                    <div className="st-row-sub">
                      {[
                        setup?.ollama_installed ? 'Ollama' : null,
                        setup?.magnitude_online
                          ? 'Magnitude'
                          : setup?.magnitude_installed
                            ? t('Magnitude (offline)', 'Magnitude (offline)')
                            : null,
                        setup?.llama_server_installed ? 'llama-server' : null,
                      ]
                        .filter(Boolean)
                        .join(' · ') || t('Detecção automática de motores locais', 'Automatic local engine detection')}
                      {setup?.dual_lane_active && friendlyCoderModel ? ` · Dual-Lane` : ''}
                    </div>
                  </div>
                  <span style={{ color: 'var(--eq-ink-4)', flexShrink: 0 }}>
                    {dualOpen ? <ChevronDown size={15} /> : <ChevronRight size={15} />}
                  </span>
                </div>

                {dualOpen && (
                  <div
                    ref={dualPanelRef}
                    id="equinox-dual-lane-panel"
                    style={{
                      padding: '12px 14px',
                      borderTop: '1px solid var(--eq-line)',
                      display: 'flex',
                      flexDirection: 'column',
                      gap: 12,
                      background: 'var(--eq-canvas)',
                    }}
                  >
                    {/* Compact 1-line engine status pills */}
                    <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap', alignItems: 'center' }}>
                      <span className="eq-pill gray" style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 11.5 }}>
                        <span className={`eq-dot ${setup?.ollama_installed ? 'green' : 'gray'}`} />
                        Ollama
                        {setup?.ollama_installed ? ` (${setup.ollama_models.length})` : ''}
                      </span>
                      <span className="eq-pill gray" style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 11.5 }}>
                        <span className={`eq-dot ${setup?.magnitude_online ? 'green' : setup?.magnitude_installed ? 'amber' : 'gray'}`} />
                        Magnitude
                        {setup?.magnitude_online
                          ? ` (${setup.magnitude_models?.length ?? 0})`
                          : setup?.magnitude_installed
                            ? ` (${t('offline', 'offline')})`
                            : ''}
                      </span>
                      <span className="eq-pill gray" style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 11.5 }}>
                        <span className={`eq-dot ${setup?.llama_server_installed ? 'green' : 'gray'}`} />
                        llama-server
                      </span>
                      {!setup?.magnitude_online && (
                        <button
                          type="button"
                          className="eq-btn soft sm"
                          disabled={busy === 'start_magnitude' || (installRunning && setup?.install_job?.backend === 'magnitude')}
                          onClick={handleStartMagnitude}
                        >
                          {busy === 'start_magnitude' || (installRunning && setup?.install_job?.backend === 'magnitude')
                            ? t('Iniciando…', 'Starting…')
                            : t('Iniciar Magnitude', 'Start Magnitude')}
                        </button>
                      )}
                    </div>

                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
                      <span id="equinox-coder-engine-lbl" style={{ fontSize: 11.5, fontWeight: 600 }}>
                        {t('Engine da faixa Coder', 'Coder lane engine')}
                      </span>
                      <div
                        className="eq-seg eq-seg-wrap"
                        role="radiogroup"
                        aria-labelledby="equinox-coder-engine-lbl"
                      >
                        {(() => {
                          const backendOpts: ReadonlyArray<readonly [CoderBackendChoice, string]> = [
                            ['same', t('Mesma', 'Same')],
                            ['ollama', 'Ollama'],
                            ['magnitude', 'Magnitude'],
                            ['llama-server', 'llama-server'],
                            ['lm-studio', 'LM Studio'],
                            ['custom', t('Custom', 'Custom')],
                          ];
                          return backendOpts.map(([id, lbl], idx) => (
                            <button
                              key={id}
                              ref={(el) => {
                                radioRefs.current[idx] = el;
                              }}
                              type="button"
                              role="radio"
                              aria-checked={coderBackend === id}
                              tabIndex={coderBackend === id ? 0 : -1}
                              disabled={dualMutating}
                              className={`eq-seg-btn ${coderBackend === id ? 'active' : ''}`}
                              onClick={() => handleSelectCoderBackend(id)}
                              onKeyDown={(e) => {
                                let nextIdx = -1;
                                if (e.key === 'ArrowRight' || e.key === 'ArrowDown') {
                                  nextIdx = (idx + 1) % backendOpts.length;
                                } else if (e.key === 'ArrowLeft' || e.key === 'ArrowUp') {
                                  nextIdx = (idx - 1 + backendOpts.length) % backendOpts.length;
                                } else if (e.key === 'Home') {
                                  nextIdx = 0;
                                } else if (e.key === 'End') {
                                  nextIdx = backendOpts.length - 1;
                                }
                                if (nextIdx >= 0) {
                                  e.preventDefault();
                                  handleSelectCoderBackend(backendOpts[nextIdx][0]);
                                  radioRefs.current[nextIdx]?.focus();
                                }
                              }}
                            >
                              {lbl}
                            </button>
                          ));
                        })()}
                      </div>
                    </div>

                    {coderBackend !== 'same' && (
                      <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
                        <div style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
                          <label
                            htmlFor="equinox-coder-model-input"
                            style={{ fontSize: 11, fontWeight: 600, color: 'var(--eq-ink-2)' }}
                          >
                            {t('Modelo da faixa Coder', 'Coder lane model')}
                          </label>
                          <input
                            id="equinox-coder-model-input"
                            className="eq-input"
                            style={{ width: '100%' }}
                            disabled={dualMutating}
                            list="equinox-coder-models"
                            placeholder={
                              coderBackend === 'magnitude'
                                ? 'qwen3-coder-30b-a3b'
                                : t('Ex.: rnj-1:latest ou qwen3.5:9b', 'e.g. rnj-1:latest or qwen3.5:9b')
                            }
                            value={coderModelInput}
                            onChange={(e) => {
                              setCoderModelInput(e.target.value);
                              setDualDirty(true);
                            }}
                          />
                        </div>
                        <div style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
                          <label
                            htmlFor="equinox-coder-endpoint-input"
                            style={{ fontSize: 11, fontWeight: 600, color: 'var(--eq-ink-2)' }}
                          >
                            {coderBackend === 'custom'
                              ? t('Endpoint (loopback ou HTTPS)', 'Endpoint (loopback or HTTPS)')
                              : t('Endpoint da faixa Coder', 'Coder lane endpoint')}
                          </label>
                          <input
                            id="equinox-coder-endpoint-input"
                            className="eq-input mono"
                            style={{ width: '100%', fontSize: 12 }}
                            disabled={dualMutating}
                            placeholder={defaultEndpointForBackend(coderBackend) || 'https://inference.example/v1'}
                            value={coderEndpointInput}
                            onChange={(e) => {
                              const nextVal = e.target.value;
                              if (shouldResetRemoteConsent(coderEndpointInput, nextVal)) {
                                setAllowRemoteEndpoint(false);
                              }
                              setCoderEndpointInput(nextVal);
                              setDualDirty(true);
                            }}
                          />
                        </div>
                        {coderBackend === 'custom' && Boolean(coderEndpointInput.trim()) && !isLoopbackEndpointUrl(coderEndpointInput) && (
                          <label
                            htmlFor="equinox-coder-remote-optin"
                            style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 11, color: 'var(--eq-ink-2)', cursor: 'pointer' }}
                          >
                            <input
                              id="equinox-coder-remote-optin"
                              type="checkbox"
                              checked={allowRemoteEndpoint}
                              disabled={dualMutating}
                              onChange={(e) => {
                                setAllowRemoteEndpoint(e.target.checked);
                                setDualDirty(true);
                              }}
                            />
                            <span>
                              {t(
                                'Confirmar envio da faixa Coder para este endpoint HTTPS remoto',
                                'Confirm routing the Coder lane to this remote HTTPS endpoint'
                              )}
                            </span>
                          </label>
                        )}
                        <datalist id="equinox-coder-models">
                          {(coderBackend === 'magnitude'
                            ? [...(setup?.magnitude_models ?? []), 'qwen3-coder-30b-a3b', 'qwen3-next-80b-a3b']
                            : setup?.ollama_models ?? []
                          )
                            .filter((v, idx, arr) => Boolean(v) && arr.indexOf(v) === idx)
                            .map((m) => (
                              <option key={m} value={m} />
                            ))}
                        </datalist>
                      </div>
                    )}

                    {coderBackend === 'magnitude' && (
                      <div style={{ fontSize: 11, color: 'var(--eq-ink-2)', lineHeight: 1.45 }}>
                        {t(
                          'Proteção WDDM ativa: em GPUs ≤ 16 GB VRAM, o Equinox descarrega modelos residentes do Ollama/llama-server antes de despachar para o Magnitude.',
                          'WDDM protection active: on ≤ 16 GB VRAM GPUs, Equinox evicts resident Ollama/llama-server weights before dispatching to Magnitude.'
                        )}
                      </div>
                    )}

                    <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, flexWrap: 'wrap' }}>
                      <button
                        type="button"
                        className="eq-btn primary sm"
                        disabled={dualMutating}
                        onClick={handleSaveDualLane}
                      >
                        {busy === 'dual_lane'
                          ? t('Salvando…', 'Saving…')
                          : installRunning
                            ? t('Aguarde a instalação…', 'Install in progress…')
                            : t('Salvar', 'Save')}
                      </button>
                    </div>

                    <div
                      style={{
                        paddingTop: 8,
                        borderTop: '1px solid var(--eq-line)',
                        fontSize: 11,
                        color: 'var(--eq-ink-3)',
                        display: 'flex',
                        alignItems: 'flex-start',
                        gap: 6,
                        lineHeight: 1.4,
                      }}
                    >
                      <ShieldCheck size={12} style={{ flexShrink: 0, marginTop: 1 }} />
                      <span>
                        {t(
                          setup?.privacy_note_magnitude_pt ||
                            'Magnitude executa um check horário de hardware. Para operação 100% offline sem telemetria, use Ollama ou llama-server.',
                          setup?.privacy_note_magnitude_en ||
                            'Magnitude performs an hourly hardware check. For 100% offline zero-telemetry inference, use Ollama or llama-server.'
                        )}
                      </span>
                    </div>
                  </div>
                )}
              </div>
            </div>
          )}

          {/* TAB 3: SHARED MEMORY & NOTES (Server-paginated, checkout-isolated, accessible) */}
          {tab === 'memory' && (() => {
            const optionByValue = new Map<string, { key: string; value: string; label: string }>();
            optionByValue.set('global', { key: '__global__', value: 'global', label: t('Global', 'Global') });
            for (const o of projectScopeOptions) {
              optionByValue.set(o.optionValue, { key: o.key, value: o.optionValue, label: o.label });
            }
            // R3-P1-04: Retain currently selected offline checkout option in dropdowns so its identity never vanishes!
            for (const activeVal of [memScopeFilter, newMemScope]) {
              if (activeVal && activeVal !== 'all' && !optionByValue.has(activeVal)) {
                const remembered = knownProjectOptionsRef.current.get(activeVal);
                if (remembered) {
                  optionByValue.set(activeVal, {
                    key: remembered.key,
                    value: remembered.optionValue,
                    label: remembered.label,
                  });
                }
              }
            }
            const scopeOptionList = Array.from(optionByValue.values());

            const reloadMemoriesLatest = (preserveWindow = false) => {
              const f = memFilterRef.current;
              const latestKey = `${f.query.trim()}|${f.scope}|${f.kind}`;
              const targetCount = preserveWindow
                ? Math.max(MEM_PAGE_SIZE, memCountRef.current)
                : MEM_PAGE_SIZE;
              void loadMemoriesPage({
                offset: 0,
                append: false,
                targetCount,
                clearOnStart: !preserveWindow || loadedFilterKeyRef.current !== latestKey,
                query: f.query,
                scope: f.scope,
                kind: f.kind,
              });
            };
            const matchingTotal = memTotalMatching ?? memories.length;
            const remainingCount = Math.max(0, matchingTotal - memories.length);
            const numLoc = locale === 'en' ? 'en-US' : 'pt-BR';
            const currentFilterKey = `${memQuery.trim()}|${memScopeFilter}|${memKindFilter}`;
            const canLoadMore = memHasMore && !memLoading && !memLoadingMore && loadedFilterKeyRef.current === currentFilterKey;

            return (
              <div style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
                {/* Search + Project Scope + Utility actions */}
                <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap', alignItems: 'center' }}>
                  <input
                    type="search"
                    className="eq-input"
                    style={{ flex: '1 1 180px' }}
                    placeholder={t('Buscar notas, decisões ou projetos…', 'Search notes, decisions, or projects…')}
                    aria-label={t('Buscar na memória compartilhada', 'Search shared memory')}
                    value={memQuery}
                    onChange={(e) => setMemQuery(e.target.value)}
                  />
                  <select
                    className="eq-input"
                    style={{ width: 'auto', minWidth: 132 }}
                    aria-label={t('Filtrar por escopo', 'Filter by project scope')}
                    value={memScopeFilter}
                    onChange={(e) => setMemScopeFilter(e.target.value)}
                  >
                    <option value="all">{t('Todos os escopos', 'All scopes')}</option>
                    {scopeOptionList.map((sc) => (
                      <option key={sc.key} value={sc.value}>
                        {sc.label}
                      </option>
                    ))}
                  </select>
                  <button
                    type="button"
                    className="eq-btn soft sm"
                    onClick={async () => {
                      try {
                        const r = await api.wikiAutoMem();
                        onToast(
                          t(
                            `${tn(r.sessions_ingested, ['sessão lida', 'sessões lidas'], ['session read', 'sessions read'])}, ${tn(r.memories_created, ['nota salva', 'notas salvas'], ['note saved', 'notes saved'])}.`,
                            `Read ${tn(r.sessions_ingested, ['sessão', 'sessões'], ['session', 'sessions'])}, saved ${tn(r.memories_created, ['nota', 'notas'], ['note', 'notes'])}.`
                          )
                        );
                        reloadMemoriesLatest();
                      } catch (err) {
                        onToast(err instanceof Error ? err.message : t('Falha ao capturar sessões.', 'Could not capture sessions.'));
                      }
                    }}
                  >
                    <Sparkles size={12} /> {t('Capturar sessões', 'Capture sessions')}
                  </button>
                  <button
                    type="button"
                    className="eq-btn soft sm"
                    onClick={async () => {
                      try {
                        const r = await api.brainConsolidate();
                        onToast(
                          t(
                            `${tn(r.created.length, ['resumo consolidado', 'resumos consolidados'], ['summary consolidated', 'summaries consolidated'])} na GPU.`,
                            `Consolidated ${tn(r.created.length, ['resumo', 'resumos'], ['summary', 'summaries'])} on local GPU.`
                          )
                        );
                        reloadMemoriesLatest();
                      } catch (err) {
                        onToast(err instanceof Error ? err.message : t('Falha ao consolidar memória.', 'Could not consolidate memory.'));
                      }
                    }}
                  >
                    {t('Consolidar', 'Consolidate')}
                  </button>
                </div>

                {/* Kind filter pills + exact server count summary */}
                <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
                  <div className="eq-seg" role="group" aria-label={t('Filtrar tipo de nota', 'Filter note kind')}>
                    {([
                      { id: 'all', label: t('Todas', 'All') },
                      { id: 'pinned', label: t('Fixadas', 'Pinned') },
                      { id: 'decision', label: t('Decisões', 'Decisions') },
                      { id: 'lesson', label: t('Lições', 'Lessons') },
                      { id: 'handoff', label: t('Bastões', 'Handoffs') },
                    ] as const).map((k) => (
                      <button
                        key={k.id}
                        type="button"
                        className={`eq-seg-btn ${memKindFilter === k.id ? 'active' : ''}`}
                        onClick={() => setMemKindFilter(k.id)}
                      >
                        {k.label}
                      </button>
                    ))}
                  </div>
                  <span style={{ fontSize: 11.5, color: 'var(--eq-ink-3)', fontVariantNumeric: 'tabular-nums' }}>
                    {memLoading
                      ? t('Buscando…', 'Searching…')
                      : t(
                          `Mostrando ${memories.length.toLocaleString(numLoc)} de ${matchingTotal.toLocaleString(numLoc)} ${matchingTotal === 1 ? 'nota' : 'notas'}${memTotalAll != null && memTotalAll > matchingTotal ? ` (${memTotalAll.toLocaleString(numLoc)} no total)` : ''}`,
                          `Showing ${memories.length.toLocaleString(numLoc)} of ${matchingTotal.toLocaleString(numLoc)} ${matchingTotal === 1 ? 'note' : 'notes'}${memTotalAll != null && memTotalAll > matchingTotal ? ` (${memTotalAll.toLocaleString(numLoc)} total)` : ''}`
                        )}
                  </span>
                </div>

                {memError && (
                  <div
                    role="alert"
                    style={{
                      padding: '8px 12px',
                      borderRadius: 8,
                      border: '1px solid rgba(220, 38, 38, 0.35)',
                      background: 'rgba(220, 38, 38, 0.08)',
                      color: 'var(--eq-red)',
                      fontSize: 12.5,
                      display: 'flex',
                      alignItems: 'center',
                      justifyContent: 'space-between',
                      gap: 8,
                    }}
                  >
                    <span>{memError}</span>
                    <button type="button" className="eq-btn ghost sm" onClick={() => reloadMemoriesLatest()}>
                      {t('Tentar novamente', 'Retry')}
                    </button>
                  </div>
                )}

                {/* Quick-add scoped note */}
                <form
                  onSubmit={async (e) => {
                    e.preventDefault();
                    if (!newMemTitle.trim() || !newMemBody.trim()) return;
                    const resolvedNew = resolveOptionToApi(newMemScope || 'global');
                    try {
                      await api.brainCreate({
                        kind: 'decision',
                        scope: resolvedNew.scope || 'global',
                        repo_key: resolvedNew.repo_key,
                        title: newMemTitle.trim(),
                        content: newMemBody.trim(),
                        source_provider: 'user',
                        tags: [],
                        pinned: true,
                      });
                      setNewMemTitle('');
                      setNewMemBody('');
                      onToast(t('Nota salva na memória compartilhada.', 'Saved to shared memory.'));
                      reloadMemoriesLatest(true);
                    } catch (err) {
                      onToast(err instanceof Error ? err.message : t('Não foi possível salvar a nota.', 'Could not save note.'));
                    }
                  }}
                  style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}
                >
                  <select
                    className="eq-input"
                    style={{ width: 'auto', minWidth: 108 }}
                    aria-label={t('Escopo da nova nota', 'Scope for new note')}
                    value={newMemScope}
                    onChange={(e) => setNewMemScope(e.target.value)}
                  >
                    {scopeOptionList.map((sc) => (
                      <option key={sc.key} value={sc.value}>
                        {sc.label}
                      </option>
                    ))}
                  </select>
                  <input
                    className="eq-input"
                    style={{ flex: '1 1 130px' }}
                    placeholder={t('Título rápido', 'Short title')}
                    value={newMemTitle}
                    onChange={(e) => setNewMemTitle(e.target.value)}
                    required
                  />
                  <input
                    className="eq-input"
                    style={{ flex: '2 1 180px' }}
                    placeholder={t('Preferência ou decisão', 'Preference or decision')}
                    value={newMemBody}
                    onChange={(e) => setNewMemBody(e.target.value)}
                    required
                  />
                  <button className="eq-btn primary sm" type="submit">
                    {t('Salvar', 'Save')}
                  </button>
                </form>

                {/* Server-paginated, keyboard-accessible expandable notes list (P2-07) */}
                <div className="st-panel">
                  {memories.length === 0 ? (
                    <div className="eq-empty" style={{ padding: 20 }}>
                      {memLoading
                        ? t('Carregando notas…', 'Loading notes…')
                        : t('Nenhuma nota encontrada para este filtro.', 'No notes match this filter.')}
                    </div>
                  ) : (
                    memories.map((m) => {
                      const isExpanded = expandedMemId === m.id;
                      const isPinning = pinningIds.has(m.id);
                      return (
                        <div key={m.id} className="st-row" style={{ alignItems: 'flex-start', gap: 10 }}>
                          <button
                            type="button"
                            aria-expanded={isExpanded}
                            onClick={() => setExpandedMemId(isExpanded ? null : m.id)}
                            style={{
                              minWidth: 0,
                              flex: 1,
                              textAlign: 'left',
                              background: 'transparent',
                              border: 'none',
                              padding: 0,
                              color: 'inherit',
                              font: 'inherit',
                              cursor: 'pointer',
                            }}
                          >
                            <div className="st-row-title" style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                              <span>{m.title}</span>
                              <span className="eq-pill gray" style={{ fontSize: 10 }}>{m.scope}</span>
                              <span className="eq-pill gray" style={{ fontSize: 10 }}>{m.kind}</span>
                            </div>
                            <div
                              className="st-row-sub"
                              style={{
                                whiteSpace: isExpanded ? 'pre-wrap' : undefined,
                                wordBreak: 'break-word',
                                marginTop: 2,
                              }}
                            >
                              {isExpanded ? m.content : m.content.length > 120 ? `${m.content.slice(0, 120)}…` : m.content}
                            </div>
                          </button>
                          <div style={{ display: 'inline-flex', gap: 4, flexShrink: 0 }}>
                            <button
                              type="button"
                              className="st-icon-btn"
                              disabled={isPinning}
                              aria-pressed={m.pinned}
                              aria-label={m.pinned ? t('Desafixar nota', 'Unpin note') : t('Fixar nota', 'Pin note')}
                              title={m.pinned ? t('Desafixar', 'Unpin') : t('Fixar', 'Pin')}
                              onClick={async () => {
                                if (pinningIds.has(m.id)) return;
                                const nextPinned = !m.pinned;
                                setPinningIds((prev) => new Set(prev).add(m.id));
                                try {
                                  await api.brainPin(m.id, nextPinned);
                                  // R2-P1-08: Reconcile server-side membership, ordering, counts & offsets cleanly!
                                  reloadMemoriesLatest(true);
                                } catch (err) {
                                  onToast(err instanceof Error ? err.message : t('Falha ao atualizar fixação.', 'Could not update pin.'));
                                } finally {
                                  setPinningIds((prev) => {
                                    const next = new Set(prev);
                                    next.delete(m.id);
                                    return next;
                                  });
                                }
                              }}
                            >
                              <Pin size={13} color={m.pinned ? 'var(--eq-blue)' : undefined} />
                            </button>
                            <button
                              type="button"
                              className="st-icon-btn"
                              aria-label={t('Remover nota', 'Delete note')}
                              onClick={async () => {
                                try {
                                  await api.brainDelete(m.id);
                                  reloadMemoriesLatest(true);
                                } catch (err) {
                                  onToast(err instanceof Error ? err.message : t('Não foi possível remover a nota.', 'Could not delete note.'));
                                }
                              }}
                            >
                              <Trash2 size={13} />
                            </button>
                          </div>
                        </div>
                      );
                    })
                  )}
                </div>

                {canLoadMore && (
                  <div style={{ display: 'flex', justifyContent: 'center' }}>
                    <button
                      type="button"
                      className="eq-btn soft sm"
                      disabled={memLoading || memLoadingMore}
                      onClick={() => {
                        const f = memFilterRef.current;
                        void loadMemoriesPage({
                          offset: memories.length,
                          append: true,
                          query: f.query,
                          scope: f.scope,
                          kind: f.kind,
                        });
                      }}
                    >
                      {memLoadingMore
                        ? t('Carregando…', 'Loading…')
                        : t(
                            `Carregar mais (${remainingCount.toLocaleString(numLoc)} restantes)`,
                            `Load more (${remainingCount.toLocaleString(numLoc)} remaining)`
                          )}
                    </button>
                  </div>
                )}
              </div>
            );
          })()}

          {/* TAB 4: UNIFIED RULES */}
          {tab === 'rules' && (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 12 }}>
                <span style={{ fontSize: 13, color: 'var(--eq-ink-2)' }}>
                  {t(
                    'Escreva uma vez e sincronize para Claude, Codex e Antigravity.',
                    'Write once and sync to Claude, Codex, and Antigravity.'
                  )}
                </span>
                <button
                  className="eq-btn soft sm"
                  onClick={async () => {
                    const r = await api.rulesSync();
                    onToast(
                      t(
                        r.message || 'Regras sincronizadas.',
                        `Synced ${r.active_rules_count} active ${r.active_rules_count === 1 ? 'rule' : 'rules'} to ${r.synced_files.length} ${r.synced_files.length === 1 ? 'file' : 'files'}.`
                      )
                    );
                  }}
                >
                  {t('Sincronizar agora', 'Sync now')}
                </button>
              </div>

              <form
                onSubmit={async (e) => {
                  e.preventDefault();
                  if (!newRuleTitle.trim() || !newRuleContent.trim()) return;
                  await api.ruleCreate({
                    title: newRuleTitle.trim(),
                    content: newRuleContent.trim(),
                    scope: 'global',
                  });
                  setNewRuleTitle('');
                  setNewRuleContent('');
                  onToast(t('Regra adicionada.', 'Rule added.'));
                  api.rulesList().then((r) => setRules(r.rules)).catch(() => {});
                }}
                style={{ display: 'flex', gap: 8 }}
              >
                <input
                  className="eq-input"
                  placeholder={t('Nome da regra', 'Rule name')}
                  value={newRuleTitle}
                  onChange={(e) => setNewRuleTitle(e.target.value)}
                  required
                />
                <input
                  className="eq-input"
                  placeholder={t('Instrução curta', 'Short instruction')}
                  value={newRuleContent}
                  onChange={(e) => setNewRuleContent(e.target.value)}
                  required
                />
                <button className="eq-btn primary sm" type="submit">
                  {t('Adicionar', 'Add')}
                </button>
              </form>

              <div className="st-panel">
                {rules.length === 0 ? (
                  <div className="eq-empty" style={{ padding: 20 }}>
                    {t(
                      'Nenhuma regra personalizada ainda. Use Adicionar acima para escrever uma regra sincronizada com Claude, Codex e Antigravity.',
                      'No custom rules yet. Click Add above to write a rule synced to Claude, Codex, and Antigravity.'
                    )}
                  </div>
                ) : rules.map((r) => (
                  <div key={r.id} className="st-row">
                    <div className="st-row-left">
                      <button
                        type="button"
                        role="switch"
                        aria-checked={Boolean(r.enabled)}
                        className={`eq-switch ${r.enabled ? 'on' : ''}`}
                        aria-label={r.title}
                        onClick={async () => {
                          try {
                            await api.ruleToggle(r.id, !r.enabled);
                            api.rulesList().then((res) => setRules(res.rules)).catch(() => {});
                          } catch (err) {
                            onToast(err instanceof Error ? err.message : t('Erro ao alternar regra.', 'Failed to toggle rule.'));
                          }
                        }}
                      />
                      <div>
                        <div className="st-row-title">{r.title}</div>
                        <div className="st-row-sub">{r.content}</div>
                      </div>
                    </div>
                    <button
                      type="button"
                      className="st-icon-btn"
                      aria-label={t('Remover regra', 'Delete rule')}
                      onClick={async () => {
                        try {
                          await api.ruleDelete(r.id);
                          setRules((prev) => prev.filter((x) => x.id !== r.id));
                        } catch (err) {
                          onToast(err instanceof Error ? err.message : t('Erro ao remover regra.', 'Failed to delete rule.'));
                        }
                      }}
                    >
                      <Trash2 size={13} />
                    </button>
                  </div>
                ))}
              </div>
            </div>
          )}

          {/* TAB 5: PHONE ACCESS (SAFE <img> QR, PAUSED STATE HIDES QR & PIN) */}
          {tab === 'remote' && (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 16 }}>
              <div className="st-panel">
                <div className="st-row">
                  <div>
                    <div className="st-row-title">{t('Acesso pelo celular', 'Phone access')}</div>
                    <div className="st-row-sub">
                      {t(
                        'Pareie seu iPhone ou Android por QR Code na mesma rede Wi-Fi ou Tailscale.',
                        'Pair your phone by QR code on the same Wi-Fi or Tailscale network.'
                      )}
                    </div>
                  </div>
                  <button
                    type="button"
                    role="switch"
                    aria-checked={Boolean(remote?.enabled)}
                    disabled={remoteLoading || remoteMutating}
                    className={`eq-switch ${remote?.enabled ? 'on' : ''}`}
                    aria-label={t('Ativar acesso pelo celular', 'Toggle phone access')}
                    onClick={async () => {
                      const seq = ++remoteSeqRef.current;
                      remoteInFlightRef.current += 1;
                      setRemoteMutating(true);
                      try {
                        const next = await api.remoteConfig({ enabled: !(remote?.enabled ?? false) });
                        if (seq !== remoteSeqRef.current) return;
                        setRemote(next);
                        setRemoteError(null);
                        onToast(
                          next.enabled
                            ? t('Acesso pelo celular ativado.', 'Phone access turned on.')
                            : t('Acesso pelo celular desligado.', 'Phone access turned off.')
                        );
                      } catch (err) {
                        if (seq === remoteSeqRef.current) {
                          onToast(err instanceof Error ? err.message : t('Erro ao atualizar acesso remoto.', 'Failed to update phone access.'));
                        }
                      } finally {
                        remoteInFlightRef.current = Math.max(0, remoteInFlightRef.current - 1);
                        if (remoteInFlightRef.current === 0) setRemoteMutating(false);
                      }
                    }}
                  />
                </div>
                {remoteLoading && (
                  <div style={{ padding: '8px 16px', fontSize: 12, color: 'var(--eq-ink-3)' }}>
                    {t('Carregando status…', 'Loading status…')}
                  </div>
                )}
                {remoteError && (
                  <div style={{ padding: '8px 16px', fontSize: 12, color: 'var(--eq-red)' }}>
                    {remoteError}
                  </div>
                )}
                <div className="st-row">
                  <div>
                    <div className="st-row-title">{t('Alertas no sistema', 'Desktop notifications')}</div>
                    <div className="st-row-sub">
                      {t(
                        'Notificação discreta quando uma IA ficar esperando sua resposta.',
                        'Quiet desktop alert when an AI is waiting on your answer.'
                      )}
                    </div>
                  </div>
                  <button
                    type="button"
                    role="switch"
                    aria-checked={Boolean(remote?.ombro_notifications)}
                    disabled={remoteLoading || remoteMutating}
                    className={`eq-switch ${remote?.ombro_notifications ? 'on' : ''}`}
                    aria-label={t('Alertas no sistema', 'Toggle desktop alerts')}
                    onClick={async () => {
                      const seq = ++remoteSeqRef.current;
                      remoteInFlightRef.current += 1;
                      setRemoteMutating(true);
                      try {
                        const next = await api.remoteConfig({
                          ombro_notifications: !(remote?.ombro_notifications ?? true),
                        });
                        if (seq !== remoteSeqRef.current) return;
                        setRemote(next);
                      } catch (err) {
                        if (seq === remoteSeqRef.current) {
                          onToast(err instanceof Error ? err.message : t('Erro ao atualizar alertas.', 'Failed to update alerts.'));
                        }
                      } finally {
                        remoteInFlightRef.current = Math.max(0, remoteInFlightRef.current - 1);
                        if (remoteInFlightRef.current === 0) setRemoteMutating(false);
                      }
                    }}
                  />
                </div>
              </div>

              {remote?.enabled ? (
                <div
                  className="st-panel-pad"
                  style={{
                    display: 'grid',
                    gridTemplateColumns: '164px 1fr',
                    gap: 20,
                    alignItems: 'center',
                  }}
                >
                  <div className="st-qr-box">
                    {qrImgSrc ? (
                      <img src={qrImgSrc} alt={t('QR Code de pareamento', 'Pairing QR code')} />
                    ) : (
                      <span style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>QR</span>
                    )}
                  </div>
                  <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                    <div>
                      <div className="st-section-label">{t('PIN de pareamento', 'Pairing PIN')}</div>
                      <div className="mono" style={{ fontSize: 28, fontWeight: 700, letterSpacing: '0.16em', marginTop: 2 }}>
                        {remote.pin ?? '—'}
                      </div>
                    </div>
                    <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)' }}>
                      <div>
                        URL: <span className="mono">{remote.preferred_url}</span>
                      </div>
                      {remote.tailscale_ip && (
                        <div style={{ color: 'var(--eq-green)', marginTop: 2 }}>
                          {t(`Tailscale detectado (${remote.tailscale_ip})`, `Tailscale detected (${remote.tailscale_ip})`)}
                        </div>
                      )}
                    </div>
                    <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                      <button
                        className="eq-btn soft sm"
                        disabled={!remote.pair_url}
                        onClick={async () => {
                          try {
                            if (!remote.pair_url || !navigator.clipboard?.writeText) throw new Error('blocked');
                            await navigator.clipboard.writeText(remote.pair_url);
                            onToast(t('Link de pareamento copiado.', 'Pairing link copied.'));
                          } catch {
                            onToast(t('Não foi possível copiar automaticamente.', 'Could not copy automatically.'));
                          }
                        }}
                      >
                        <Copy size={12} /> {t('Copiar link', 'Copy link')}
                      </button>
                      <button
                        className="eq-btn soft sm"
                        onClick={async () => {
                          const next = await api.remoteRotate();
                          setRemote(next);
                          onToast(t('Novo PIN gerado.', 'New PIN generated.'));
                        }}
                      >
                        <RefreshCw size={12} /> {t('Novo PIN', 'New PIN')}
                      </button>
                    </div>
                  </div>
                </div>
              ) : (
                <div className="st-panel-pad" style={{ fontSize: 13, color: 'var(--eq-ink-2)' }}>
                  {t(
                    'Acesso pelo celular está desligado. Ative a chave acima para gerar o QR Code e o PIN.',
                    'Phone access is off. Turn on the switch above to show the QR code and PIN.'
                  )}
                </div>
              )}
            </div>
          )}

          {/* TAB 6: GLASS-BOX PRIVACY, EMPIRICAL BENCHMARK & BETA DIAGNOSTICS */}
          {tab === 'privacy' && (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 16 }}>
              <div className="st-panel">
                <div className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
                  <div style={{ display: 'flex', alignItems: 'flex-start', justifyContent: 'space-between', gap: 12 }}>
                    <div>
                      <div className="st-row-title" style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                        <ShieldCheck size={15} color="var(--eq-green)" />
                        {t('Telemetria Caixa-de-Vidro & Benchmark Empírico', 'Glass-Box Telemetry & Empirical Benchmark')}
                      </div>
                      <div className="st-row-sub" style={{ marginTop: 4 }}>
                        {t(
                          'Desligado por padrão. Ajude a calibrar GPUs locais e construir um benchmark aberto e real de IA (eqx-bench/v1) — inspecione o JSON exato antes de qualquer envio.',
                          'Off by default. Help calibrate local GPUs and build an open, applied AI benchmark (eqx-bench/v1) — inspect the exact JSON before anything leaves your machine.'
                        )}
                      </div>
                    </div>
                    <span className={`eq-pill ${telemCfg?.level === 'off' || !telemCfg ? 'gray' : 'green'}`}>
                      {telemCfg?.level === 'beta_diagnostics'
                        ? t('Beta Completo', 'Full Beta')
                        : telemCfg?.level === 'benchmark'
                          ? t('Benchmark', 'Benchmark')
                          : t('Desligado', 'Off')}
                    </span>
                  </div>

                  {/* 3-level transparent selector */}
                  <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fit, minmax(170px, 1fr))', gap: 8 }}>
                    {(
                      [
                        {
                          id: 'off' as const,
                          title: t('Desligado', 'Off'),
                          desc: t('Zero bytes enviados pela rede.', 'Zero telemetry bytes ever leave your machine.'),
                        },
                        {
                          id: 'benchmark' as const,
                          title: t('Benchmark Empírico', 'Empirical Benchmark'),
                          desc: t(
                            'Só métricas numéricas e enums (hardware, modelo, verificação, rework, ROI).',
                            'Numbers & enums only (hardware, model, verify tier, rework, net ROI).'
                          ),
                        },
                        {
                          id: 'beta_diagnostics' as const,
                          title: t('Beta Diagnóstico', 'Full Beta Diagnostics'),
                          desc: t(
                            'Benchmark + carga p50/p95, guards de RAM/VRAM, erros categorizados e linha de panic.',
                            'Benchmark + p50/p95 load, RAM/VRAM guards, error codes & internal panic line.'
                          ),
                        },
                      ]
                    ).map((opt) => {
                      const active = (telemCfg?.level ?? 'off') === opt.id;
                      return (
                        <button
                          key={opt.id}
                          type="button"
                          disabled={telemLoading}
                          onClick={async () => {
                            setTelemLoading(true);
                            try {
                              const next = await api.telemetryUpdateConfig({
                                level: opt.id,
                                prompted_beta_consent: true,
                              });
                              setTelemCfg(next);
                              onToast(
                                opt.id === 'off'
                                  ? t('Telemetria desligada.', 'Telemetry turned off.')
                                  : t('Preferência de telemetria salva.', 'Telemetry preference saved.')
                              );
                              if (telemViewMode === 'preview') {
                                const prev = await api.telemetryPreview(opt.id === 'beta_diagnostics');
                                setTelemPreview(prev);
                              }
                            } catch (err) {
                              onToast(err instanceof Error ? err.message : t('Falha ao salvar.', 'Failed to save.'));
                            } finally {
                              setTelemLoading(false);
                            }
                          }}
                          style={{
                            textAlign: 'left',
                            padding: '10px 12px',
                            borderRadius: 10,
                            cursor: 'pointer',
                            background: active ? 'var(--eq-blue-soft)' : 'var(--eq-subtle)',
                            border: `1.5px solid ${active ? 'var(--eq-blue)' : 'var(--eq-line)'}`,
                            color: 'var(--eq-ink)',
                            display: 'flex',
                            flexDirection: 'column',
                            gap: 4,
                          }}
                        >
                          <div style={{ fontSize: 12.5, fontWeight: 600, display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                            <span>{opt.title}</span>
                            {active && <Check size={13} color="var(--eq-blue)" />}
                          </div>
                          <div style={{ fontSize: 11.5, color: 'var(--eq-ink-2)', lineHeight: 1.35 }}>{opt.desc}</div>
                        </button>
                      );
                    })}
                  </div>

                  {/* Hard privacy guarantee banner */}
                  <div
                    style={{
                      padding: '9px 12px',
                      borderRadius: 8,
                      background: 'var(--eq-canvas)',
                      border: '1px solid var(--eq-line)',
                      fontSize: 11.5,
                      color: 'var(--eq-ink-2)',
                      lineHeight: 1.45,
                    }}
                  >
                    <strong style={{ color: 'var(--eq-ink)' }}>
                      {t('Nunca sai da sua máquina:', 'Never leaves your machine:')}
                    </strong>{' '}
                    {t(
                      'código-fonte, diffs, prompts, nomes de projetos/repositórios, caminhos de arquivo, variáveis de ambiente, chaves/tokens ou stdout livre. Firewall anti-PII ativo no cliente e no servidor.',
                      'source code, diffs, prompts, project/repo names, file paths, env vars, API keys/tokens, or raw command output. Enforced by both client and server PII firewalls.'
                    )}
                  </div>

                  {/* Live status & actions */}
                  <div
                    style={{
                      display: 'flex',
                      flexWrap: 'wrap',
                      alignItems: 'center',
                      justifyContent: 'space-between',
                      gap: 10,
                      fontSize: 12,
                      color: 'var(--eq-ink-2)',
                    }}
                  >
                    <div style={{ display: 'flex', flexDirection: 'column', gap: 2 }}>
                      <div>
                        {t('ID anônimo:', 'Anonymous ID:')}{' '}
                        <span className="mono" style={{ color: 'var(--eq-ink)' }}>
                          {telemCfg?.install_id || '—'}
                        </span>
                      </div>
                      <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                        {t(
                          `${telemCfg?.pending_observations ?? 0} pendentes · ${telemCfg?.total_sent_lifetime ?? 0} contribuídas`,
                          `${telemCfg?.pending_observations ?? 0} pending · ${telemCfg?.total_sent_lifetime ?? 0} contributed`
                        )}
                        {telemCfg?.last_sent_at
                          ? ` · ${t('último envio', 'last sent')} ${new Date(telemCfg.last_sent_at).toLocaleString()}`
                          : ''}
                      </div>
                      {telemCfg?.last_error && (
                        <div style={{ fontSize: 11.5, color: 'var(--eq-red)' }}>{telemCfg.last_error}</div>
                      )}
                    </div>

                    <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                      <button
                        type="button"
                        className="eq-btn soft sm"
                        disabled={telemLoading}
                        onClick={async () => {
                          if (telemViewMode === 'preview') {
                            setTelemViewMode('none');
                            return;
                          }
                          setTelemLoading(true);
                          try {
                            const prev = await api.telemetryPreview(
                              (telemCfg?.level ?? 'beta_diagnostics') !== 'benchmark'
                            );
                            setTelemPreview(prev);
                            setTelemViewMode('preview');
                          } catch (err) {
                            onToast(err instanceof Error ? err.message : t('Erro ao gerar preview.', 'Preview failed.'));
                          } finally {
                            setTelemLoading(false);
                          }
                        }}
                      >
                        {telemViewMode === 'preview'
                          ? t('Ocultar JSON', 'Hide JSON')
                          : t('Inspecionar JSON exato', 'Inspect exact JSON')}
                      </button>

                      {telemCfg?.has_last_sent_payload && (
                        <button
                          type="button"
                          className="eq-btn ghost sm"
                          disabled={telemLoading}
                          onClick={async () => {
                            if (telemViewMode === 'last') {
                              setTelemViewMode('none');
                              return;
                            }
                            setTelemLoading(true);
                            try {
                              const last = await api.telemetryLastSent();
                              setTelemLastSent(last);
                              setTelemViewMode('last');
                            } finally {
                              setTelemLoading(false);
                            }
                          }}
                        >
                          {t('Último enviado', 'Last sent')}
                        </button>
                      )}

                      <button
                        type="button"
                        className="eq-btn primary sm"
                        disabled={telemSending}
                        onClick={async () => {
                          setTelemSending(true);
                          try {
                            const res = await api.telemetrySendNow({
                              include_diagnostics: true,
                              manual_bundle: true,
                            });
                            onToast(
                              t(
                                `Diagnóstico enviado (${res.observations_accepted} obs · ${(res.payload_bytes / 1024).toFixed(1)} KB). Obrigado!`,
                                `Diagnostics sent (${res.observations_accepted} obs · ${(res.payload_bytes / 1024).toFixed(1)} KB). Thank you!`
                              )
                            );
                            await loadTelemetryTab();
                          } catch (err) {
                            onToast(
                              err instanceof Error
                                ? err.message
                                : t('Falha ao enviar diagnóstico.', 'Failed to send diagnostics.')
                            );
                          } finally {
                            setTelemSending(false);
                          }
                        }}
                      >
                        {telemSending
                          ? t('Enviando…', 'Sending…')
                          : t('Enviar pacote de diagnóstico', 'Send diagnostic bundle')}
                      </button>

                      <button
                        type="button"
                        className="eq-btn ghost sm"
                        disabled={telemLoading}
                        onClick={async () => {
                          setTelemLoading(true);
                          try {
                            const next = await api.telemetryUpdateConfig({ rotate_install_id: true });
                            setTelemCfg(next);
                            onToast(t('Novo ID anônimo gerado.', 'New anonymous ID generated.'));
                          } finally {
                            setTelemLoading(false);
                          }
                        }}
                      >
                        <RefreshCw size={12} /> {t('Resetar ID', 'Rotate ID')}
                      </button>
                    </div>
                  </div>
                </div>
              </div>

              {/* Glass-Box JSON inspector */}
              {telemViewMode === 'preview' && telemPreview && (
                <div className="st-panel">
                  <div className="st-row" style={{ gap: 8 }}>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                      <span className="st-row-title" style={{ fontSize: 12.5 }}>
                        {t('Preview exato do próximo envio', 'Exact preview of next payload')}
                      </span>
                      <span className="eq-pill green" style={{ fontSize: 10 }}>
                        {t('Auditoria PII: OK', 'PII Audit: PASS')}
                      </span>
                      <span style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                        {(telemPreview.payload_bytes / 1024).toFixed(1)} KB · {telemPreview.pending_observations}{' '}
                        {t('observações', 'observations')}
                      </span>
                    </div>
                    <button
                      type="button"
                      className="eq-btn ghost sm"
                      onClick={async () => {
                        try {
                          await navigator.clipboard.writeText(JSON.stringify(telemPreview.payload, null, 2));
                          onToast(t('JSON copiado.', 'JSON copied.'));
                        } catch {
                          onToast(t('Não foi possível copiar.', 'Could not copy.'));
                        }
                      }}
                    >
                      <Copy size={12} /> {t('Copiar JSON', 'Copy JSON')}
                    </button>
                  </div>
                  <div className="st-panel-pad" style={{ paddingTop: 0 }}>
                    <pre
                      className="mono"
                      style={{
                        margin: 0,
                        padding: '10px 12px',
                        borderRadius: 8,
                        background: 'var(--eq-canvas)',
                        border: '1px solid var(--eq-line)',
                        fontSize: 11,
                        maxHeight: 300,
                        overflow: 'auto',
                        whiteSpace: 'pre-wrap',
                        wordBreak: 'break-word',
                        color: 'var(--eq-ink-2)',
                      }}
                    >
                      {JSON.stringify(telemPreview.payload, null, 2)}
                    </pre>
                  </div>
                </div>
              )}

              {telemViewMode === 'last' && telemLastSent && (
                <div className="st-panel">
                  <div className="st-row">
                    <span className="st-row-title" style={{ fontSize: 12.5 }}>
                      {t('Último payload enviado', 'Last transmitted payload')}
                    </span>
                    <span style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                      {telemLastSent.payload_bytes
                        ? `${(telemLastSent.payload_bytes / 1024).toFixed(1)} KB`
                        : '—'}
                    </span>
                  </div>
                  <div className="st-panel-pad" style={{ paddingTop: 0 }}>
                    <pre
                      className="mono"
                      style={{
                        margin: 0,
                        padding: '10px 12px',
                        borderRadius: 8,
                        background: 'var(--eq-canvas)',
                        border: '1px solid var(--eq-line)',
                        fontSize: 11,
                        maxHeight: 280,
                        overflow: 'auto',
                        whiteSpace: 'pre-wrap',
                        wordBreak: 'break-word',
                        color: 'var(--eq-ink-2)',
                      }}
                    >
                      {JSON.stringify(telemLastSent.payload, null, 2)}
                    </pre>
                  </div>
                </div>
              )}
            </div>
          )}
        </div>
      </div>
    </Overlay>
  );
}
