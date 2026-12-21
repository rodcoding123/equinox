import { Component, lazy, ReactNode, Suspense, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import {
  Brain,
  Check,
  ChevronDown,
  Copy,
  FolderGit2,
  Globe,
  Keyboard,
  Moon,
  MoreHorizontal,
  Search,
  Settings,
  Smartphone,
  Sun,
  X,
} from 'lucide-react';
import {
  AdaptiveDashboard,
  AgoraSnapshot,
  api,
  getRemoteToken,
  LiveTopologySnapshot,
  OverviewPayload,
  RemoteStatus,
  setRemoteToken,
  SetupStatus,
} from './api';
import {
  fetchCached,
  getCached,
  getCachedIfFresh,
  invalidateCachedPrefix,
  isStaleError,
  patchCachedSilent,
  prefetchAllViews,
  prefetchTab,
} from './cache';
import { Overlay } from './components/Overlay';
import { hasActiveFocusTrap, registerNonModalOverlay } from './hooks/useFocusTrap';
import { useLocale } from './i18n';
import {
  applySetupSnapshot,
  applySetupSseEvent,
  buildDuplicateProjectNameSet,
  buildNeeds,
  buildProjectCheckoutLabelMap,
  createDualLaneWatermark,
  createSetupSyncState,
  DualLaneWatermark,
  formatInstallJobFeedback,
  isSetupSseConfigChanging,
  markSetupRefreshFailed,
  nextAi,
  normalizeRepoKey,
  ProjectScope,
  qrSvgToDataUri,
  reconcileSetupAndWatermark,
  SetupSyncState,
} from './selectors';
import { useTheme } from './theme';
import { NowView } from './views/NowView';
import type { HealthDrawer } from './views/HealthView';
import type { SettingsTab } from './components/StudioSettingsModal';

const FlowView = lazy(() => import('./views/FlowView').then((m) => ({ default: m.FlowView })));
const HealthView = lazy(() => import('./views/HealthView').then((m) => ({ default: m.HealthView })));
const StudioSettingsModal = lazy(() =>
  import('./components/StudioSettingsModal').then((m) => ({ default: m.StudioSettingsModal }))
);
const CommandPalette = lazy(() =>
  import('./components/CommandPalette').then((m) => ({ default: m.CommandPalette }))
);

export type Tab = 'now' | 'flow' | 'health';

export interface ToastAction {
  label: string;
  onClick: () => void;
}

export type ShowToastFn = (msg: string, action?: ToastAction) => void;

export interface CoordinateIntent {
  repoPath: string;
  project: string;
  provider?: string;
  filesPreview?: string[];
  gitStatusUnavailable?: boolean;
  coordinationRecorded?: boolean;
}

class ViewErrorBoundary extends Component<
  { children: ReactNode; locale: 'pt' | 'en'; onReset?: () => void },
  { hasError: boolean }
> {
  state = { hasError: false };
  static getDerivedStateFromError() {
    return { hasError: true };
  }
  render() {
    if (this.state.hasError) {
      const isEn = this.props.locale === 'en';
      return (
        <div className="st-panel-pad" style={{ textAlign: 'center', padding: '40px 20px' }}>
          <div style={{ fontSize: 15, fontWeight: 600 }}>
            {isEn ? 'Something went wrong loading this view.' : 'Algo deu errado ao carregar esta tela.'}
          </div>
          <div style={{ fontSize: 13, color: 'var(--eq-ink-3)', marginTop: 6 }}>
            {isEn
              ? 'Reload to continue safely — your daemon and data were not affected.'
              : 'Recarregue para continuar com segurança — seu daemon e dados não foram afetados.'}
          </div>
          <button
            type="button"
            className="eq-btn primary sm"
            style={{ marginTop: 14 }}
            onClick={() => {
              this.setState({ hasError: false });
              this.props.onReset?.();
            }}
          >
            {isEn ? 'Reload view' : 'Recarregar tela'}
          </button>
        </div>
      );
    }
    return this.props.children;
  }
}

const IS_MAC = typeof navigator !== 'undefined' && /Mac|iPhone|iPad|iPod/i.test(navigator.platform || navigator.userAgent);

function readPersistedProjectScope(): ProjectScope | null {
  try {
    const raw = sessionStorage.getItem('eqx:scope:project');
    if (!raw) return null;
    const parsed = JSON.parse(raw) as Partial<ProjectScope>;
    if (parsed && typeof parsed.key === 'string' && typeof parsed.name === 'string' && parsed.name.trim()) {
      return {
        key: parsed.key,
        name: parsed.name,
        repoPath: typeof parsed.repoPath === 'string' ? parsed.repoPath : null,
      };
    }
  } catch {
    /* ignore storage errors */
  }
  return null;
}

function writePersistedProjectScope(scope: ProjectScope | null) {
  try {
    if (!scope) sessionStorage.removeItem('eqx:scope:project');
    else sessionStorage.setItem('eqx:scope:project', JSON.stringify(scope));
  } catch {
    /* ignore storage errors */
  }
}

export default function App() {
  const { locale, toggle: toggleLocale, t, tn } = useLocale();
  const { isDark, toggle: toggleTheme } = useTheme();
  const [tab, setTab] = useState<Tab>('now');
  const [overview, setOverview] = useState<OverviewPayload | null>(() => getCached('overview'));
  const [setup, setSetup] = useState<SetupStatus | null>(() => getCached('setup:status'));
  const [refreshTick, setRefreshTick] = useState(0);
  const sseTimerRef = useRef<number | null>(null);
  const toastTimerRef = useRef<number | null>(null);
  const [toast, setToast] = useState<{ msg: string; action?: ToastAction } | null>(null);

  // Sync browser tab title with active PT/EN locale
  useEffect(() => {
    document.title = locale === 'en' ? 'Equinox — Your AIs in sync' : 'Equinox — Suas IAs em sincronia';
  }, [locale]);

  const [settingsTab, setSettingsTab] = useState<SettingsTab | null>(null);
  const [betaConsentVisible, setBetaConsentVisible] = useState(false);

  useEffect(() => {
    let active = true;
    api
      .telemetryConfig()
      .then((cfg) => {
        if (active && !cfg.prompted_beta_consent && cfg.level === 'off') {
          setBetaConsentVisible(true);
        }
      })
      .catch(() => {});
    return () => {
      active = false;
    };
  }, []);
  const [cmdOpen, setCmdOpen] = useState(false);
  const [shortcutsOpen, setShortcutsOpen] = useState(false);
  const [qrOpen, setQrOpen] = useState(false);
  const [qrStatus, setQrStatus] = useState<RemoteStatus | null>(null);
  const [qrLoading, setQrLoading] = useState(false);
  const [qrCopied, setQrCopied] = useState(false);
  const [requestedHealthDrawer, setRequestedHealthDrawer] = useState<HealthDrawer>(null);
  const [requestedFlowSub, setRequestedFlowSub] = useState<'map' | 'runs' | 'automations' | null>(null);
  const [requestedRunId, setRequestedRunId] = useState<string | null>(null);
  const [requestedDispatchOpen, setRequestedDispatchOpen] = useState(false);
  const [requestedHandoffOpen, setRequestedHandoffOpen] = useState(false);
  const [coordIntent, setCoordIntent] = useState<CoordinateIntent | null>(null);
  const clearCoordIntent = useCallback(() => setCoordIntent(null), []);
  const clearRequestedDrawer = useCallback(() => setRequestedHealthDrawer(null), []);
  const clearRequestedFlow = useCallback(() => {
    setRequestedFlowSub(null);
    setRequestedRunId(null);
  }, []);
  const clearRequestedDispatch = useCallback(() => setRequestedDispatchOpen(false), []);
  const clearRequestedHandoff = useCallback(() => setRequestedHandoffOpen(false), []);

  // Cycle 3: Global persistent Project Switcher scope shared across Now, Flow, Health, Settings Memory & Ctrl+K
  const [projectScope, setProjectScopeState] = useState<ProjectScope | null>(() => readPersistedProjectScope());
  const setProjectScope = useCallback((next: ProjectScope | null) => {
    setProjectScopeState(next);
    writePersistedProjectScope(next);
  }, []);
  const [agoraLive, setAgoraLive] = useState<AgoraSnapshot | null>(() => getCached('agora'));
  const [topoLive, setTopoLive] = useState<LiveTopologySnapshot | null>(() => getCached('topology'));
  const [scopeMenuOpen, setScopeMenuOpen] = useState(false);
  const scopeTriggerRef = useRef<HTMLButtonElement>(null);
  const scopeMenuRef = useRef<HTMLDivElement>(null);

  // Non-modal topbar `[⋯]` menu (no inert lock; Escape/Tab/outside click close; Arrow keys rove)
  const [menuOpen, setMenuOpen] = useState(false);
  const menuTriggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);

  // Urgent needs count synced with `buildNeeds()` so Now-tab amber dot matches Now hero (C15-CL-M01)
  const [urgentNeedsCount, setUrgentNeedsCount] = useState<number>(() => {
    const ag = getCached<AgoraSnapshot>('agora');
    const tp = getCached<LiveTopologySnapshot>('topology');
    const st = getCached<SetupStatus>('setup:status');
    const ad = getCached<AdaptiveDashboard>('adaptive');
    const rec = nextAi(tp, st, ag, ad);
    return buildNeeds(ag, tp, rec, locale, ad, st).urgentCount;
  });

  useEffect(() => {
    const onNeeds = (ev: Event) => {
      const detail = (ev as CustomEvent<{ urgentCount?: number }>).detail;
      if (typeof detail?.urgentCount === 'number') setUrgentNeedsCount(detail.urgentCount);
    };
    window.addEventListener('equinox:needs-count', onNeeds);
    return () => window.removeEventListener('equinox:needs-count', onNeeds);
  }, []);

  // Recompute urgent needs count & live project switcher data whenever cache refreshes (P2-04: always honor TTL freshness)
  useEffect(() => {
    const ag = getCached<AgoraSnapshot>('agora');
    const tp = getCached<LiveTopologySnapshot>('topology');
    const ad = getCached<AdaptiveDashboard>('adaptive');
    if (ag) {
      setAgoraLive(ag);
      const rec = nextAi(tp, setup, ag, ad);
      setUrgentNeedsCount(buildNeeds(ag, tp, rec, locale, ad, setup).urgentCount);
    }
    if (tp) {
      setTopoLive(tp);
    }
    let alive = true;
    fetchCached('agora', () => api.agoraGet(), { maxAgeMs: 20_000 })
      .then((fresh) => {
        if (!alive) return;
        setAgoraLive(fresh);
        const latestTp = getCached<LiveTopologySnapshot>('topology') ?? tp;
        const latestAd = getCached<AdaptiveDashboard>('adaptive') ?? ad;
        const rec = nextAi(latestTp, setup, fresh, latestAd);
        setUrgentNeedsCount(buildNeeds(fresh, latestTp, rec, locale, latestAd, setup).urgentCount);
      })
      .catch(() => {});
    fetchCached('topology', () => api.orchestratorTopology(), { maxAgeMs: 15_000 })
      .then((freshTp) => {
        if (!alive) return;
        setTopoLive(freshTp);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [refreshTick, setup, locale, tab]);

  // Also refresh live Agora + Topology whenever Ctrl+K opens (respecting short TTL so stale snapshots never stick)
  useEffect(() => {
    if (!cmdOpen) return;
    let alive = true;
    fetchCached('agora', () => api.agoraGet(), { maxAgeMs: 10_000 })
      .then((fresh) => {
        if (alive) setAgoraLive(fresh);
      })
      .catch(() => {});
    fetchCached('topology', () => api.orchestratorTopology(), { maxAgeMs: 10_000 })
      .then((fresh) => {
        if (alive) setTopoLive(fresh);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [cmdOpen]);

  // Non-modal topbar Project Switcher keyboard/outside-click behavior + R2-P2-02 TTL refresh on open
  useEffect(() => {
    if (!scopeMenuOpen) return;
    let alive = true;
    fetchCached('agora', () => api.agoraGet(), { maxAgeMs: 12_000 })
      .then((fresh) => {
        if (alive) setAgoraLive(fresh);
      })
      .catch(() => {});
    const unregister = registerNonModalOverlay();
    const firstItem = scopeMenuRef.current?.querySelector<HTMLButtonElement>('[role="menuitemradio"]');
    firstItem?.focus();
    const onDown = (e: MouseEvent) => {
      const target = e.target as Node | null;
      if (scopeMenuRef.current?.contains(target) || scopeTriggerRef.current?.contains(target)) return;
      setScopeMenuOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      const items = Array.from(
        scopeMenuRef.current?.querySelectorAll<HTMLButtonElement>('[role="menuitemradio"]') ?? []
      );
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        setScopeMenuOpen(false);
        scopeTriggerRef.current?.focus();
        return;
      }
      if (e.key === 'Tab') {
        setScopeMenuOpen(false);
        return;
      }
      if (!items.length) return;
      const curIdx = items.indexOf(document.activeElement as HTMLButtonElement);
      if (e.key === 'ArrowDown') {
        e.preventDefault();
        items[(curIdx + 1 + items.length) % items.length].focus();
      } else if (e.key === 'ArrowUp') {
        e.preventDefault();
        items[(curIdx - 1 + items.length) % items.length].focus();
      } else if (e.key === 'Home') {
        e.preventDefault();
        items[0].focus();
      } else if (e.key === 'End') {
        e.preventDefault();
        items[items.length - 1].focus();
      }
    };
    document.addEventListener('mousedown', onDown);
    document.addEventListener('keydown', onKey, true);
    return () => {
      alive = false;
      unregister();
      document.removeEventListener('mousedown', onDown);
      document.removeEventListener('keydown', onKey, true);
    };
  }, [scopeMenuOpen]);

  const duplicateProjectNames = useMemo(
    () => buildDuplicateProjectNameSet((agoraLive?.projects ?? []).filter((p) => p.project && p.project.toLowerCase() !== 'sessões gerais')),
    [agoraLive]
  );

  const scopeProjects = useMemo<Array<ProjectScope & { label: string }>>(() => {
    const raw = (agoraLive?.projects ?? []).filter(
      (p) => p.project && p.project.toLowerCase() !== 'sessões gerais'
    );
    const sorted = [...raw].sort((a, b) => {
      const aAct = a.sessions.some((s) => s.state === 'working' || s.state === 'needs_attention') ? 0 : 1;
      const bAct = b.sessions.some((s) => s.state === 'working' || s.state === 'needs_attention') ? 0 : 1;
      if (aAct !== bAct) return aAct - bAct;
      return a.project.localeCompare(b.project);
    });
    const base = sorted.map((p) => ({
      key: p.project_key || p.repo_path || p.project,
      name: p.project,
      repoPath: p.repo_path ?? null,
    }));
    const labelMap = buildProjectCheckoutLabelMap(base);
    return base.map((item) => ({
      ...item,
      label: labelMap.get(item.key) ?? item.name,
    }));
  }, [agoraLive]);

  // P1-04: Reconcile persisted projectScope against live Agora projects so renamed/relocated/removed
  // checkouts never keep serving stale repo paths to Dispatch or Automations.
  useEffect(() => {
    if (!agoraLive || !projectScope) return;
    const matchByKey = scopeProjects.find((p) => p.key === projectScope.key);
    const sRepo = normalizeRepoKey(projectScope.repoPath);
    const match =
      matchByKey ??
      (sRepo ? scopeProjects.find((p) => normalizeRepoKey(p.repoPath) === sRepo) : undefined);
    if (!match) {
      setProjectScope(null);
      return;
    }
    if (
      match.key !== projectScope.key ||
      match.name !== projectScope.name ||
      (match.repoPath ?? null) !== (projectScope.repoPath ?? null)
    ) {
      setProjectScope({ key: match.key, name: match.name, repoPath: match.repoPath });
    }
  }, [agoraLive, scopeProjects, projectScope, setProjectScope]);

  const activeScopeLabel = useMemo(() => {
    if (!projectScope) return '';
    return scopeProjects.find((p) => p.key === projectScope.key)?.label ?? projectScope.name;
  }, [projectScope, scopeProjects]);

  // Non-modal menu keyboard, outside-click, and focus-trap registration
  useEffect(() => {
    if (!menuOpen) return;
    const unregister = registerNonModalOverlay();
    const firstVisibleItem = Array.from(
      menuRef.current?.querySelectorAll<HTMLButtonElement>('[role="menuitem"]') ?? []
    ).find((el) => el.offsetParent !== null && !el.disabled);
    firstVisibleItem?.focus();

    const onDown = (e: MouseEvent) => {
      const target = e.target as Node | null;
      if (menuRef.current?.contains(target) || menuTriggerRef.current?.contains(target)) return;
      setMenuOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      const items = Array.from(
        menuRef.current?.querySelectorAll<HTMLButtonElement>('[role="menuitem"]') ?? []
      ).filter((el) => el.offsetParent !== null);
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        setMenuOpen(false);
        menuTriggerRef.current?.focus();
        return;
      }
      if (e.key === 'Tab') {
        setMenuOpen(false);
        return;
      }
      if (!items.length) return;
      const curIdx = items.indexOf(document.activeElement as HTMLButtonElement);
      if (e.key === 'ArrowDown') {
        e.preventDefault();
        items[(curIdx + 1 + items.length) % items.length].focus();
      } else if (e.key === 'ArrowUp') {
        e.preventDefault();
        items[(curIdx - 1 + items.length) % items.length].focus();
      } else if (e.key === 'Home') {
        e.preventDefault();
        items[0].focus();
      } else if (e.key === 'End') {
        e.preventDefault();
        items[items.length - 1].focus();
      }
    };
    document.addEventListener('mousedown', onDown);
    document.addEventListener('keydown', onKey, true);
    return () => {
      unregister();
      document.removeEventListener('mousedown', onDown);
      document.removeEventListener('keydown', onKey, true);
    };
  }, [menuOpen]);

  const openQrPopover = useCallback(async () => {
    // M12-02: Clear stale pairing status immediately before fetching so disabled state never flashes old PIN/QR!
    setQrStatus(null);
    setQrOpen(true);
    setQrLoading(true);
    try {
      const st = await api.remoteStatus();
      setQrStatus(st);
    } catch {
      setQrStatus(null);
    } finally {
      setQrLoading(false);
    }
  }, []);

  const closeQrPopover = useCallback(() => {
    setQrOpen(false);
    setQrStatus(null);
  }, []);

  // Mobile Remote PIN Pairing Gate
  const [needsPairing, setNeedsPairing] = useState(false);
  const [pairPin, setPairPin] = useState('');
  const [pairErr, setPairErr] = useState<string | null>(null);

  const showToast: ShowToastFn = useCallback((msg, action) => {
    if (toastTimerRef.current) window.clearTimeout(toastTimerRef.current);
    setToast({ msg, action });
    toastTimerRef.current = window.setTimeout(() => {
      setToast((curr) => (curr?.msg === msg ? null : curr));
    }, action ? 6500 : 3800);
  }, []);

  // M-08 + M3 + F-M02 + L-04: Single atomic SetupSyncState ref driven exclusively by
  // `applySetupSnapshot` and `applySetupSseEvent` so cross-daemon SSE events NEVER construct a
  // mixed-instance SetupStatus and duplicate terminal SSE revisions NEVER fire duplicate toasts!
  const loadSeqRef = useRef(0);
  const overviewSeqRef = useRef(0);
  const setupLoadSeqRef = useRef(0);
  const lastCommittedSetupSeqRef = useRef(0);
  const pendingSetupRetryTimerRef = useRef<number | null>(null);
  const pendingSetupRetryCountRef = useRef(0);
  const rejectedSetupRetryCountRef = useRef(0);
  const sseSetupSeqRef = useRef(0);
  const setupSyncRef = useRef<SetupSyncState<SetupStatus>>(createSetupSyncState<SetupStatus>());
  // C11-M02: Hoist Dual-Lane watermark ABOVE StudioSettingsModal mount so remounting Settings
  // or daemon restarts NEVER permit stale older saves to emit toasts or clobber editor state!
  const dualLaneWatermarkRef = useRef<DualLaneWatermark>(createDualLaneWatermark());
  const localeRef = useRef(locale);
  useEffect(() => {
    localeRef.current = locale;
  }, [locale]);

  useEffect(() => {
    return () => {
      if (pendingSetupRetryTimerRef.current !== null) {
        window.clearTimeout(pendingSetupRetryTimerRef.current);
        pendingSetupRetryTimerRef.current = null;
      }
    };
  }, []);

  const loadOverview = useCallback(async (force = false) => {
    const reqOvSeq = ++overviewSeqRef.current;
    try {
      const ov = await fetchCached('overview', () => api.overview(), { maxAgeMs: 12_000, force });
      if (reqOvSeq !== overviewSeqRef.current) return;
      setOverview(ov);
      setNeedsPairing(false);
    } catch {
      // handled by auth-required event if remote 401
    }
  }, []);

  const loadSetup = useCallback(async (force = false) => {
    const reqSetupSeq = ++setupLoadSeqRef.current;
    const sseSeqAtStart = sseSetupSeqRef.current;
    try {
      // C14-M02: Bypass `fetchCached` epoch cancellation for forced setup loads so an overlapping
      // failing replacement request can NEVER discard an earlier fulfilled newer-daemon snapshot!
      const st =
        (!force ? getCachedIfFresh<SetupStatus>('setup:status', 12_000) : null) ??
        (await api.setupStatus());
      // C13-M04 + C14-M02: Adopt fulfilled snapshots whenever no NEWER snapshot has committed!
      if (reqSetupSeq <= lastCommittedSetupSeqRef.current) return;
      if (pendingSetupRetryTimerRef.current !== null) {
        window.clearTimeout(pendingSetupRetryTimerRef.current);
        pendingSetupRetryTimerRef.current = null;
      }
      pendingSetupRetryCountRef.current = 0;
      const staleSnapshot = sseSetupSeqRef.current > sseSeqAtStart;
      // C14-M03: Share authoritative retirement history across setup snapshots, SSE & saves!
      const res = applySetupSnapshot(
        setupSyncRef.current,
        st,
        staleSnapshot,
        dualLaneWatermarkRef.current.retiredInstanceIds
      );
      const synced = reconcileSetupAndWatermark(res.nextState, dualLaneWatermarkRef.current);
      setupSyncRef.current = synced.setupSync;
      dualLaneWatermarkRef.current = synced.watermark;
      if (res.accepted) {
        rejectedSetupRetryCountRef.current = 0;
        lastCommittedSetupSeqRef.current = reqSetupSeq;
        patchCachedSilent<SetupStatus>('setup:status', () => synced.setupSync.setup);
        setSetup(synced.setupSync.setup);
        setNeedsPairing(false);
      } else if (res.shouldRefetch) {
        if (rejectedSetupRetryCountRef.current < 4) {
          rejectedSetupRetryCountRef.current += 1;
          invalidateCachedPrefix('setup:');
          if (pendingSetupRetryTimerRef.current !== null) {
            window.clearTimeout(pendingSetupRetryTimerRef.current);
          }
          pendingSetupRetryTimerRef.current = window.setTimeout(() => {
            pendingSetupRetryTimerRef.current = null;
            setRefreshTick((n) => n + 1);
          }, 600);
        }
      }
    } catch (err) {
      if (reqSetupSeq === setupLoadSeqRef.current && lastCommittedSetupSeqRef.current < reqSetupSeq) {
        setupSyncRef.current = markSetupRefreshFailed(setupSyncRef.current);
        if (
          setupSyncRef.current.pendingSseJob !== null ||
          setupSyncRef.current.pendingTerminalBarrier !== null
        ) {
          if (isStaleError(err)) {
            setRefreshTick((n) => n + 1);
          } else if (pendingSetupRetryCountRef.current < 4) {
            pendingSetupRetryCountRef.current += 1;
            if (pendingSetupRetryTimerRef.current !== null) {
              window.clearTimeout(pendingSetupRetryTimerRef.current);
            }
            pendingSetupRetryTimerRef.current = window.setTimeout(() => {
              pendingSetupRetryTimerRef.current = null;
              invalidateCachedPrefix('setup:');
              setRefreshTick((n) => n + 1);
            }, 1500);
          }
        }
      }
    }
  }, []);

  const loadCore = useCallback((force = false) => {
    loadSeqRef.current += 1;
    // C13-M04: Never block setup adoption on overview via Promise.all / Promise.allSettled!
    void loadOverview(force);
    void loadSetup(force);
  }, [loadOverview, loadSetup]);

  // Auto-pair if phone scanned QR link `/?remote=1&pin=123456`
  useEffect(() => {
    const params = new URLSearchParams(window.location.search);
    const pinFromUrl = params.get('pin');
    if (pinFromUrl && /^\d{6}$/.test(pinFromUrl)) {
      api
        .remotePair(pinFromUrl)
        .then((res) => {
          setRemoteToken(res.token);
          window.history.replaceState({}, '', '/');
          setNeedsPairing(false);
          setRefreshTick((n) => n + 1);
        })
        .catch(() => {
          setPairPin(pinFromUrl);
          setNeedsPairing(true);
        });
    }
  }, []);

  useEffect(() => {
    const onAuthReq = () => setNeedsPairing(true);
    window.addEventListener('equinox:auth-required', onAuthReq);
    return () => window.removeEventListener('equinox:auth-required', onAuthReq);
  }, []);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        e.preventDefault();
        setMenuOpen(false);
        setScopeMenuOpen(false);
        setCmdOpen((v) => !v);
        return;
      }
      // Suspend global single-key navigation (`1`/`2`/`3`/`?`) whenever ANY modal, drawer, palette, or menu holds focus!
      const tag = (e.target as HTMLElement | null)?.tagName;
      const modalActive = cmdOpen || Boolean(settingsTab) || qrOpen || menuOpen || scopeMenuOpen || hasActiveFocusTrap();
      if (
        e.metaKey ||
        e.ctrlKey ||
        e.altKey ||
        tag === 'INPUT' ||
        tag === 'TEXTAREA' ||
        tag === 'SELECT' ||
        (e.target as HTMLElement | null)?.isContentEditable
      ) {
        return;
      }
      if (e.key === '?' && shortcutsOpen) {
        e.preventDefault();
        setShortcutsOpen(false);
        return;
      }
      if (modalActive) return;
      if (e.key === '1') setTab('now');
      else if (e.key === '2') setTab('flow');
      else if (e.key === '3') setTab('health');
      else if (e.key === '?') {
        e.preventDefault();
        setShortcutsOpen(true);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [cmdOpen, settingsTab, qrOpen, menuOpen, scopeMenuOpen, shortcutsOpen]);

  useEffect(() => {
    loadCore(refreshTick > 0);
    if (refreshTick === 0) {
      prefetchAllViews();
    }
  }, [loadCore, refreshTick]);

  useEffect(() => {
    window.scrollTo({ top: 0, behavior: 'instant' as ScrollBehavior });
  }, [tab]);

  useEffect(() => {
    const tok = getRemoteToken();
    const url = tok ? `/api/events?token=${encodeURIComponent(tok)}` : '/api/events';
    const es = new EventSource(url);
    es.onmessage = (ev) => {
      try {
        const msg = JSON.parse(ev.data) as { type?: string; data?: unknown };
        if (msg.type === 'arena_progress' || msg.type === 'arena_finished' || msg.type === 'arena_updated') {
          // C12-M12: Single invalidation owner — invalidate BEFORE dispatching `equinox:arena` so
          // ArenaPanel's replacement `loadArena(true)` is never invalidated by its own dispatcher!
          if (msg.type === 'arena_finished' || msg.type === 'arena_updated') {
            invalidateCachedPrefix('arena');
            invalidateCachedPrefix('topology');
          }
          window.dispatchEvent(new CustomEvent('equinox:arena', { detail: msg }));
          window.dispatchEvent(new CustomEvent('equinox:flow', { detail: msg }));
          return;
        }
        if (msg.type === 'economics_updated' || msg.type === 'adaptive_updated') {
          invalidateCachedPrefix('economics:');
          invalidateCachedPrefix('adaptive');
          invalidateCachedPrefix('topology');
        }
        if (msg.type === 'active_economy_updated') {
          invalidateCachedPrefix('topology');
          invalidateCachedPrefix('overview');
          window.dispatchEvent(new CustomEvent('equinox:flow', { detail: msg }));
        }
        if (msg.type === 'setup_updated') {
          const job = msg.data as SetupStatus['install_job'] | undefined;
          if (job && typeof job === 'object' && typeof job.state === 'string') {
            const effectivePrevInst =
              setupSyncRef.current.pendingSseJob?.instance_id ||
              setupSyncRef.current.setup?.install_job?.instance_id;
            const sseRes = applySetupSseEvent(
              setupSyncRef.current,
              job,
              dualLaneWatermarkRef.current.retiredInstanceIds
            );
            if (!sseRes.accepted) {
              setupSyncRef.current = sseRes.nextState;
              // F-M02 + C14-M03: Reject stale, retired-instance, or duplicate terminal SSE BEFORE any side effect!
              return;
            }
            // C18-M01 + C19-M01: Compare against effective pending-or-displayed instance so repeated
            // running progress ticks from B while displayed setup is still A don't starve snapshots!
            if (isSetupSseConfigChanging(sseRes, effectivePrevInst, job)) {
              sseSetupSeqRef.current += 1;
            }
            const prevSetup = setupSyncRef.current.setup;
            const synced = reconcileSetupAndWatermark(sseRes.nextState, dualLaneWatermarkRef.current);
            setupSyncRef.current = synced.setupSync;
            dualLaneWatermarkRef.current = synced.watermark;
            if (synced.setupSync.setup !== prevSetup) {
              setSetup(synced.setupSync.setup);
            }
            if (sseRes.emitTerminalEffects) {
              invalidateCachedPrefix('setup:');
              invalidateCachedPrefix('models:');
              invalidateCachedPrefix('arena');
              invalidateCachedPrefix('profile:');
              invalidateCachedPrefix('topology');
              window.dispatchEvent(new CustomEvent('equinox:setup-done', { detail: job }));
              const feedback = formatInstallJobFeedback(job, localeRef.current);
              if (feedback) showToast(feedback);
              if (sseRes.shouldRefetch) {
                setRefreshTick((n) => n + 1);
              }
              return;
            }
            if (sseRes.shouldRefetch) {
              invalidateCachedPrefix('setup:');
              setRefreshTick((n) => n + 1);
              return;
            }
            // C10-M08: Foreign-daemon progress coalesced into already in-flight refresh, OR same-daemon running progress!
            if (job.state === 'running' || sseRes.nextState.pendingSseJob !== null) return;
          }
          invalidateCachedPrefix('setup:');
          invalidateCachedPrefix('models:');
          invalidateCachedPrefix('arena');
          invalidateCachedPrefix('topology');
          invalidateCachedPrefix('adaptive');
          window.dispatchEvent(new CustomEvent('equinox:setup-done', { detail: msg.data }));
          setRefreshTick((n) => n + 1);
        }
        if (msg.type === 'models_intel_updated' || msg.type === 'profile_updated') {
          invalidateCachedPrefix('setup:');
          invalidateCachedPrefix('models:');
          invalidateCachedPrefix('profile:');
          invalidateCachedPrefix('agora');
          invalidateCachedPrefix('topology');
        }
        if (
          msg.type === 'work_order_step' ||
          msg.type === 'queue_updated' ||
          msg.type === 'work_order_updated' ||
          msg.type === 'lease_updated' ||
          msg.type === 'message_updated'
        ) {
          invalidateCachedPrefix('topology');
          window.dispatchEvent(new CustomEvent('equinox:flow', { detail: msg }));
          if (msg.type === 'work_order_step') return;
        }
      } catch {
        // non-JSON heartbeat
      }
      if (sseTimerRef.current) window.clearTimeout(sseTimerRef.current);
      sseTimerRef.current = window.setTimeout(() => {
        setRefreshTick((n) => n + 1);
      }, 1100);
    };
    return () => {
      if (sseTimerRef.current) window.clearTimeout(sseTimerRef.current);
      es.close();
    };
  }, [needsPairing, showToast]);

  const handleRefreshGpuBriefing = useCallback(async () => {
    showToast(t('Atualizando resumo na GPU local…', 'Refreshing local GPU briefing…'));
    try {
      await api.ombroRefreshGpu();
      invalidateCachedPrefix('agora');
      setRefreshTick((n) => n + 1);
      showToast(t('Resumo atualizado.', 'Briefing updated.'));
    } catch {
      showToast(t('Não foi possível atualizar agora.', 'Could not refresh right now.'));
    }
  }, [showToast, t]);

  async function handlePairSubmit(e: React.FormEvent) {
    e.preventDefault();
    setPairErr(null);
    try {
      const res = await api.remotePair(pairPin.trim());
      setRemoteToken(res.token);
      setNeedsPairing(false);
      setRefreshTick((n) => n + 1);
      showToast(t('Celular pareado com o Equinox.', 'Phone paired with Equinox.'));
    } catch (err) {
      setPairErr(err instanceof Error ? err.message : t('PIN inválido.', 'Invalid PIN.'));
    }
  }

  const qrImgSrc = useMemo(() => qrSvgToDataUri(qrStatus?.qr_svg), [qrStatus?.qr_svg]);

  if (needsPairing) {
    return (
      <div style={{ minHeight: '100vh', display: 'grid', placeItems: 'center', padding: 20 }}>
        <div
          className="st-modal"
          role="dialog"
          aria-modal="true"
          aria-label="Equinox Remote"
          style={{ maxWidth: 380 }}
        >
          <div className="st-drawer-head">
            <div className="st-brand">
              <div className="st-brand-mark" aria-hidden="true" />
              <span className="st-brand-name">Equinox Remote</span>
            </div>
          </div>
          <form onSubmit={handlePairSubmit} style={{ padding: 20, display: 'flex', flexDirection: 'column', gap: 12 }}>
            <div style={{ fontSize: 13.5, color: 'var(--eq-ink-2)' }}>
              {t('Digite o PIN de 6 dígitos exibido em ', 'Enter the 6-digit PIN shown in ')}
              <strong>{t('Mais opções → Usar no celular', 'More options → Use on your phone')}</strong>
              {t(' no seu computador.', ' on your computer.')}
            </div>
            <input
              className="eq-input mono"
              aria-label={t('PIN de pareamento de 6 dígitos', '6-digit pairing PIN')}
              style={{ fontSize: 22, textAlign: 'center', letterSpacing: '0.2em' }}
              placeholder="000000"
              maxLength={6}
              value={pairPin}
              onChange={(e) => setPairPin(e.target.value)}
              autoFocus
            />
            {pairErr && <div style={{ fontSize: 12.5, color: 'var(--eq-red)' }}>{pairErr}</div>}
            <button className="eq-btn primary" type="submit">{t('Conectar celular', 'Connect phone')}</button>
          </form>
        </div>
      </div>
    );
  }

  const localReady = setup?.local_ready ?? overview?.engine.status === 'ready';
  const localStandby = !localReady && overview?.engine.status === 'idle_unloaded';
  const installing = setup?.install_job.state === 'running';
  const gpuHasNews = installing || (!localReady && !localStandby);
  const kbdShortcut = IS_MAC ? '⌘K' : 'Ctrl K';
  const nowHasNews = urgentNeedsCount > 0 && tab !== 'now';

  return (
    <div>
      {/* Calm Grid-Centered Topbar: Brand · 3 Centered Tabs · Search Pill + [⋯] Menu */}
      <div className="st-top-wrap">
        <header className="st-float-bar">
          <div className="st-brand-cluster">
            <button
              type="button"
              className="st-brand"
              style={{ background: 'none', border: 'none', padding: '2px 4px', borderRadius: 8 }}
              onClick={() => setTab('now')}
              aria-label={t('Equinox — voltar para Agora', 'Equinox — return to Now')}
            >
              <div className="st-brand-mark" aria-hidden="true" />
              <span className="st-brand-name">Equinox</span>
            </button>

            <div className="st-scope-wrap">
              <button
                ref={scopeTriggerRef}
                type="button"
                className={`st-scope-btn ${projectScope ? 'is-scoped' : ''}`}
                aria-haspopup="menu"
                aria-expanded={scopeMenuOpen}
                aria-label={
                  projectScope
                    ? t(`Filtro de projeto: ${activeScopeLabel}`, `Project scope: ${activeScopeLabel}`)
                    : t('Filtrar por projeto: Todos projetos', 'Filter by project: All projects')
                }
                onClick={() => {
                  setMenuOpen(false);
                  setScopeMenuOpen((v) => !v);
                }}
              >
                <FolderGit2 size={12} aria-hidden="true" style={{ flexShrink: 0 }} />
                <span className="st-scope-label">
                  {projectScope ? activeScopeLabel : t('Todos projetos', 'All projects')}
                </span>
                <ChevronDown size={11} aria-hidden="true" style={{ flexShrink: 0, opacity: 0.72 }} />
              </button>

              {scopeMenuOpen && (
                <div
                  ref={scopeMenuRef}
                  className="st-scope-menu"
                  role="menu"
                  aria-label={t('Selecionar escopo de projeto', 'Select project scope')}
                >
                  <button
                    type="button"
                    role="menuitemradio"
                    aria-checked={!projectScope}
                    className="st-menu-item"
                    onClick={() => {
                      setProjectScope(null);
                      setScopeMenuOpen(false);
                      scopeTriggerRef.current?.focus();
                    }}
                  >
                    <span>{t('Todos os projetos', 'All projects')}</span>
                    {!projectScope && <Check size={13} color="var(--eq-blue)" aria-hidden="true" />}
                  </button>
                  {scopeProjects.length > 0 && <div className="st-menu-sep" role="separator" />}
                  {scopeProjects.map((sp) => {
                    const active = projectScope?.key === sp.key;
                    const projObj = (agoraLive?.projects ?? []).find(
                      (p) => (p.project_key || p.repo_path || p.project) === sp.key
                    );
                    const isLive = Boolean(
                      projObj?.sessions.some((s) => s.state === 'working' || s.state === 'needs_attention')
                    );
                    return (
                      <button
                        key={sp.key}
                        type="button"
                        role="menuitemradio"
                        aria-checked={active}
                        className="st-menu-item"
                        onClick={() => {
                          setProjectScope({ key: sp.key, name: sp.name, repoPath: sp.repoPath });
                          setScopeMenuOpen(false);
                          scopeTriggerRef.current?.focus();
                        }}
                      >
                        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 7, minWidth: 0 }}>
                          <span className={`eq-dot ${isLive ? 'blue' : 'gray'}`} style={{ width: 6, height: 6 }} />
                          <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                            {sp.label}
                          </span>
                        </span>
                        {active && <Check size={13} color="var(--eq-blue)" aria-hidden="true" />}
                      </button>
                    );
                  })}
                  {scopeProjects.length === 0 && (
                    <div style={{ padding: '8px 10px', fontSize: 12, color: 'var(--eq-ink-3)' }}>
                      {t('Nenhum projeto ativo detectado ainda.', 'No active projects detected yet.')}
                    </div>
                  )}
                </div>
              )}
            </div>
          </div>

          <nav className="st-nav" aria-label={t('Navegação principal', 'Primary navigation')}>
            <button
              className={`st-nav-btn ${tab === 'now' ? 'active' : ''} ${nowHasNews ? 'has-news' : ''}`}
              aria-label={
                nowHasNews
                  ? t(
                      `Agora — ${tn(urgentNeedsCount, ['coisa precisa', 'coisas precisam'], ['thing needs', 'things need'])} de você`,
                      `Now — ${tn(urgentNeedsCount, ['coisa precisa', 'coisas precisam'], ['thing needs', 'things need'])} you`
                    )
                  : undefined
              }
              onMouseEnter={() => prefetchTab('now')}
              onClick={() => setTab('now')}
            >
              {t('Agora', 'Now')}
            </button>
            <button
              className={`st-nav-btn ${tab === 'flow' ? 'active' : ''}`}
              onMouseEnter={() => prefetchTab('flow')}
              onClick={() => setTab('flow')}
            >
              {t('Fluxo', 'Flow')}
            </button>
            <button
              className={`st-nav-btn ${tab === 'health' ? 'active' : ''}`}
              onMouseEnter={() => prefetchTab('health')}
              onClick={() => setTab('health')}
            >
              {t('Saúde', 'Health')}
            </button>
          </nav>

          <div className="st-actions">
            {gpuHasNews && (
              <button
                className="st-pill-btn"
                onClick={() => setSettingsTab('local')}
                title={t('Configurar GPU local', 'Set up local GPU')}
              >
                <span className={`eq-dot ${installing ? 'amber' : 'gray'}`} />
                {installing ? t('Baixando…', 'Downloading…') : t('Configurar GPU', 'Set up GPU')}
              </button>
            )}

            <button
              type="button"
              className="st-search-pill"
              onClick={() => setCmdOpen(true)}
              aria-label={t('Buscar ou ir para…', 'Search or jump to…')}
            >
              <Search size={13} aria-hidden="true" />
              <span>{t('Buscar ou ir para…', 'Search or jump to…')}</span>
              <kbd>{kbdShortcut}</kbd>
            </button>

            <button
              ref={menuTriggerRef}
              type="button"
              className="st-icon-btn"
              aria-haspopup="menu"
              aria-expanded={menuOpen}
              aria-label={t('Mais opções', 'More options')}
              onClick={() => setMenuOpen((v) => !v)}
            >
              <MoreHorizontal size={15} aria-hidden="true" />
            </button>

            {menuOpen && (
              <div
                ref={menuRef}
                className="st-menu"
                role="menu"
                aria-label={t('Mais opções', 'More options')}
              >
                <button
                  type="button"
                  role="menuitem"
                  className="st-menu-item st-menu-mobile-only"
                  onClick={() => {
                    setMenuOpen(false);
                    setCmdOpen(true);
                  }}
                >
                  <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
                    <Search size={14} aria-hidden="true" /> {t('Buscar', 'Search')}
                  </span>
                  <span style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>{kbdShortcut}</span>
                </button>
                <button
                  type="button"
                  role="menuitem"
                  className="st-menu-item"
                  onClick={() => {
                    toggleTheme();
                    setMenuOpen(false);
                    menuTriggerRef.current?.focus();
                  }}
                >
                  <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
                    {isDark ? <Sun size={14} aria-hidden="true" /> : <Moon size={14} aria-hidden="true" />}
                    {t('Aparência', 'Appearance')}
                  </span>
                  <span style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                    {isDark ? t('Noite', 'Night') : t('Dia', 'Day')}
                  </span>
                </button>
                <button
                  type="button"
                  role="menuitem"
                  className="st-menu-item"
                  onClick={() => {
                    toggleLocale();
                    setMenuOpen(false);
                    menuTriggerRef.current?.focus();
                  }}
                >
                  <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
                    <Globe size={14} aria-hidden="true" />
                    {t('Idioma', 'Language')}
                  </span>
                  <span style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>{locale.toUpperCase()}</span>
                </button>
                <div className="st-menu-sep" role="separator" />
                <button
                  type="button"
                  role="menuitem"
                  className="st-menu-item"
                  onClick={() => {
                    setMenuOpen(false);
                    openQrPopover();
                  }}
                >
                  <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
                    <Smartphone size={14} aria-hidden="true" />
                    {t('Usar no celular', 'Use on your phone')}
                  </span>
                </button>
                <button
                  type="button"
                  role="menuitem"
                  className="st-menu-item"
                  onClick={() => {
                    setMenuOpen(false);
                    setSettingsTab('connections');
                  }}
                >
                  <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
                    <Settings size={14} aria-hidden="true" />
                    {t('Ajustes', 'Settings')}
                  </span>
                </button>
                <button
                  type="button"
                  role="menuitem"
                  className="st-menu-item"
                  onClick={() => {
                    setMenuOpen(false);
                    setShortcutsOpen(true);
                  }}
                >
                  <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
                    <Keyboard size={14} aria-hidden="true" />
                    {t('Atalhos de teclado', 'Keyboard shortcuts')}
                  </span>
                  <span style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>?</span>
                </button>
              </div>
            )}
          </div>
        </header>
      </div>

      {/* Main Content */}
      <main className="st-main">
        {betaConsentVisible && (
          <div
            className="st-panel"
            role="region"
            aria-label={t('Convite de diagnósticos do Beta', 'Beta diagnostics invite')}
            style={{
              marginBottom: 14,
              padding: '12px 16px',
              display: 'flex',
              alignItems: 'center',
              justifyContent: 'space-between',
              gap: 12,
              flexWrap: 'wrap',
              borderColor: 'var(--eq-line)',
            }}
          >
            <div style={{ minWidth: 220, flex: '1 1 320px' }}>
              <div style={{ fontSize: 13, fontWeight: 600, color: 'var(--eq-ink)' }}>
                {t(
                  'Ajude a calibrar GPUs reais e construir um benchmark empírico de IA',
                  'Help calibrate real GPUs & build an empirical AI benchmark'
                )}
              </div>
              <div style={{ fontSize: 12, color: 'var(--eq-ink-2)', marginTop: 2 }}>
                {t(
                  'Desligado por padrão. Compartilhe apenas métricas anônimas de hardware, carga e verificação (zero código, prompts ou nomes de projetos).',
                  'Off by default. Share anonymous hardware, system load & verification metrics only (zero code, prompts, or project names).'
                )}
              </div>
            </div>
            <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
              <button
                type="button"
                className="eq-btn primary sm"
                onClick={async () => {
                  try {
                    await api.telemetryUpdateConfig({
                      level: 'beta_diagnostics',
                      prompted_beta_consent: true,
                    });
                    setBetaConsentVisible(false);
                    showToast(
                      t(
                        'Diagnóstico do Beta ativado. Você pode ver o JSON ou desligar a qualquer hora em Ajustes.',
                        'Beta diagnostics enabled. Inspect the exact JSON or turn off anytime in Settings.'
                      )
                    );
                  } catch {
                    showToast(t('Falha ao salvar preferência.', 'Failed to save preference.'));
                  }
                }}
              >
                {t('Ativar Beta Diagnóstico', 'Enable Beta Diagnostics')}
              </button>
              <button
                type="button"
                className="eq-btn soft sm"
                onClick={() => {
                  setBetaConsentVisible(false);
                  setSettingsTab('privacy');
                }}
              >
                {t('Ver JSON primeiro', 'Inspect JSON first')}
              </button>
              <button
                type="button"
                className="eq-btn ghost sm"
                onClick={async () => {
                  setBetaConsentVisible(false);
                  await api.telemetryUpdateConfig({ prompted_beta_consent: true }).catch(() => {});
                }}
              >
                {t('Manter desligado', 'Keep off')}
              </button>
            </div>
          </div>
        )}

        {projectScope && (
          <div className="st-scope-banner" role="region" aria-label={t('Filtro de projeto ativo', 'Active project scope')}>
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 7, minWidth: 0 }}>
              <FolderGit2 size={13} color="var(--eq-blue)" aria-hidden="true" style={{ flexShrink: 0 }} />
              <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                {t('Escopo:', 'Scoped to')} <strong>{activeScopeLabel}</strong>
              </span>
            </span>
            <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flexShrink: 0 }}>
              <button
                type="button"
                className="eq-btn ghost sm"
                onClick={() => setSettingsTab('memory')}
              >
                <Brain size={12} aria-hidden="true" /> {t('Notas', 'Notes')}
              </button>
              <button
                type="button"
                className="eq-btn soft sm"
                onClick={() => setProjectScope(null)}
              >
                <X size={12} aria-hidden="true" /> {t('Ver todos', 'Show all')}
              </button>
            </div>
          </div>
        )}

        {tab === 'now' &&
          (overview && setup ? (
            <ViewErrorBoundary locale={locale} onReset={() => setRefreshTick((n) => n + 1)}>
              <NowView
                overview={overview}
                setup={setup}
                topology={topoLive}
                refreshTick={refreshTick}
                projectScope={projectScope}
                onClearProjectScope={() => setProjectScope(null)}
                requestedHandoffOpen={requestedHandoffOpen}
                onClearRequestedHandoff={clearRequestedHandoff}
                onNavigate={setTab}
                onCoordinateCollision={(intent) => {
                  setCoordIntent(intent);
                  setTab('flow');
                }}
                onOpenSettings={(s) => setSettingsTab(s ?? 'connections')}
                onOpenHealthDrawer={(d) => setRequestedHealthDrawer(d)}
                onRefresh={() => setRefreshTick((n) => n + 1)}
                onToast={showToast}
              />
            </ViewErrorBoundary>
          ) : (
            <div className="eq-skeleton-stack" aria-busy="true" aria-label={t('Carregando Equinox…', 'Loading Equinox…')}>
              <div className="eq-skeleton" style={{ height: 42, width: '48%' }} />
              <div className="eq-skeleton" style={{ height: 84, width: '100%' }} />
              <div className="eq-skeleton" style={{ height: 220, width: '100%' }} />
            </div>
          ))}

        {tab === 'flow' && (
          <ViewErrorBoundary locale={locale} onReset={() => setRefreshTick((n) => n + 1)}>
            <Suspense
              fallback={
                <div className="eq-skeleton-stack">
                  <div className="eq-skeleton" style={{ height: 40, width: '36%' }} />
                  <div className="eq-skeleton" style={{ height: 360, width: '100%' }} />
                </div>
              }
            >
              <FlowView
                refreshTick={refreshTick}
                setup={setup}
                projectScope={projectScope}
                requestedSub={requestedFlowSub}
                requestedRunId={requestedRunId}
                onClearRequestedFlow={clearRequestedFlow}
                requestedDispatchOpen={requestedDispatchOpen}
                onClearRequestedDispatch={clearRequestedDispatch}
                onOpenMemory={() => setSettingsTab('memory')}
                coordIntent={coordIntent}
                onClearCoordIntent={clearCoordIntent}
                onRefresh={() => setRefreshTick((n) => n + 1)}
                onToast={showToast}
              />
            </Suspense>
          </ViewErrorBoundary>
        )}

        {tab === 'health' && (
          <ViewErrorBoundary locale={locale} onReset={() => setRefreshTick((n) => n + 1)}>
            <Suspense
              fallback={
                <div className="eq-skeleton-stack">
                  <div className="eq-skeleton" style={{ height: 40, width: '36%' }} />
                  <div className="eq-skeleton" style={{ height: 110, width: '100%' }} />
                  <div className="eq-skeleton" style={{ height: 260, width: '100%' }} />
                </div>
              }
            >
              <HealthView
                refreshTick={refreshTick}
                setup={setup}
                projectScope={projectScope}
                duplicateProjectNames={duplicateProjectNames}
                onClearProjectScope={() => setProjectScope(null)}
                requestedDrawer={requestedHealthDrawer}
                onClearRequestedDrawer={clearRequestedDrawer}
                onToast={showToast}
              />
            </Suspense>
          </ViewErrorBoundary>
        )}
      </main>

      {/* Settings Modal Sheet (rendered inside <Overlay> portal) */}
      {settingsTab && (
        <Suspense fallback={null}>
          <StudioSettingsModal
            initialTab={settingsTab}
            setup={setup}
            projectScope={projectScope}
            availableProjects={scopeProjects}
            dualLaneWatermarkRef={dualLaneWatermarkRef}
            getSetupDaemonState={() => ({
              retiredInstanceIds: new Set([
                ...setupSyncRef.current.retiredInstanceIds,
                ...dualLaneWatermarkRef.current.retiredInstanceIds,
              ]),
              activeInstanceId:
                setupSyncRef.current.pendingSseJob?.instance_id ??
                setupSyncRef.current.setup?.install_job?.instance_id ??
                null,
            })}
            onClose={() => setSettingsTab(null)}
            onRefresh={() => setRefreshTick((n) => n + 1)}
            onToast={showToast}
          />
        </Suspense>
      )}

      {/* Command Palette (rendered inside <Overlay> portal — works nested over any drawer!) */}
      {cmdOpen && (
        <Suspense fallback={null}>
          <CommandPalette
            open={cmdOpen}
            onClose={() => setCmdOpen(false)}
            agora={agoraLive}
            topology={topoLive}
            recentRuns={overview?.recent_work_orders ?? []}
            projectScope={projectScope}
            onSelectProjectScope={setProjectScope}
            onNavigate={setTab}
            onOpenFlowSub={(s, runId) => {
              setRequestedFlowSub(s);
              setRequestedRunId(runId ?? null);
              setTab('flow');
            }}
            onOpenDispatch={() => {
              setRequestedDispatchOpen(true);
              setTab('flow');
            }}
            onOpenHandoff={() => {
              setRequestedHandoffOpen(true);
              setTab('now');
            }}
            onOpenHealthDrawer={(d) => setRequestedHealthDrawer(d)}
            onOpenSettings={(s) => setSettingsTab(s)}
            onOpenShortcuts={() => setShortcutsOpen(true)}
            onRefreshBriefing={handleRefreshGpuBriefing}
          />
        </Suspense>
      )}

      {/* Phone Pairing Modal (<Overlay> portal, safe <img> QR, paused state hides QR & PIN!) */}
      <Overlay
        open={qrOpen}
        onClose={closeQrPopover}
        variant="modal"
        ariaLabel={t('Usar no celular', 'Use on your phone')}
        style={{ maxWidth: 420 }}
      >
        <div className="st-drawer-head">
          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
            <Smartphone size={15} />
            <h3 className="st-drawer-title">{t('Usar no celular', 'Use on your phone')}</h3>
          </div>
          <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={closeQrPopover}>
            <X size={14} />
          </button>
        </div>
        <div style={{ padding: '18px 20px', display: 'flex', flexDirection: 'column', gap: 14 }}>
          {qrLoading ? (
            <div className="eq-skeleton" style={{ height: 152, width: '100%' }} />
          ) : qrStatus ? (
            qrStatus.enabled ? (
              <>
                <div style={{ display: 'flex', gap: 16, alignItems: 'center', flexWrap: 'wrap' }}>
                  <div className="st-qr-box">
                    {qrImgSrc ? (
                      <img src={qrImgSrc} alt={t('QR Code de pareamento', 'Pairing QR code')} />
                    ) : (
                      <span style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>QR</span>
                    )}
                  </div>
                  <div style={{ flex: 1, minWidth: 160, display: 'flex', flexDirection: 'column', gap: 8 }}>
                    <div>
                      <div className="st-section-label">{t('PIN de pareamento', 'Pairing PIN')}</div>
                      <div className="mono" style={{ fontSize: 24, fontWeight: 700, letterSpacing: '0.14em', marginTop: 2 }}>
                        {qrStatus.pin}
                      </div>
                    </div>
                    <div style={{ fontSize: 12, color: 'var(--eq-ink-2)', wordBreak: 'break-all' }}>
                      <span className="mono">{qrStatus.preferred_url}</span>
                    </div>
                    <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                      <button
                        className="eq-btn soft sm"
                        onClick={async () => {
                          try {
                            const urlToCopy = qrStatus.pair_url || qrStatus.preferred_url;
                            if (!urlToCopy || !navigator.clipboard?.writeText) throw new Error('blocked');
                            await navigator.clipboard.writeText(urlToCopy);
                            setQrCopied(true);
                            showToast(t('Link de pareamento copiado.', 'Pairing link copied.'));
                            setTimeout(() => setQrCopied(false), 2000);
                          } catch {
                            showToast(t('Não foi possível copiar o link.', 'Could not copy pairing link.'));
                          }
                        }}
                      >
                        {qrCopied ? <Check size={12} /> : <Copy size={12} />}
                        {qrCopied ? t('Copiado', 'Copied') : t('Copiar link', 'Copy link')}
                      </button>
                      <button
                        className="eq-btn ghost sm"
                        onClick={() => {
                          setQrOpen(false);
                          setSettingsTab('remote');
                        }}
                      >
                        {t('Ajustes', 'Settings')}
                      </button>
                    </div>
                  </div>
                </div>
                <p style={{ margin: 0, fontSize: 12, color: 'var(--eq-ink-3)', lineHeight: 1.5 }}>
                  {t(
                    'Escaneie com a câmera do celular na mesma rede Wi-Fi ou Tailscale para acompanhar seus projetos e aprovar mudanças.',
                    'Scan with your phone camera on the same Wi-Fi or Tailscale network to check projects and approve changes.'
                  )}
                </p>
              </>
            ) : (
              <div style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
                <div style={{ fontSize: 15, fontWeight: 600 }}>
                  {t('Acesso pelo celular desligado', 'Phone access is off')}
                </div>
                <p style={{ margin: 0, fontSize: 13, color: 'var(--eq-ink-2)', lineHeight: 1.5 }}>
                  {t(
                    'O Equinox só aceita conexões deste computador até você ativar o acesso na rede local ou Tailscale.',
                    'Equinox only accepts connections from this computer until you enable local network or Tailscale access.'
                  )}
                </p>
                <div>
                  <button
                    className="eq-btn primary sm"
                    onClick={() => {
                      setQrOpen(false);
                      setSettingsTab('remote');
                    }}
                  >
                    {t('Abrir ajustes do celular', 'Open phone settings')}
                  </button>
                </div>
              </div>
            )
          ) : (
            <p style={{ margin: 0, fontSize: 13, color: 'var(--eq-ink-3)' }}>
              {t('Não foi possível ler o status do celular agora.', 'Could not load phone pairing status right now.')}
            </p>
          )}
        </div>
      </Overlay>

      {/* Keyboard Shortcuts Cheat Sheet (`?`) */}
      <Overlay
        open={shortcutsOpen}
        onClose={() => setShortcutsOpen(false)}
        variant="modal"
        ariaLabel={t('Atalhos de teclado', 'Keyboard shortcuts')}
        style={{ maxWidth: 420 }}
      >
        <div className="st-drawer-head">
          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
            <Keyboard size={15} />
            <h3 className="st-drawer-title">{t('Atalhos de teclado', 'Keyboard shortcuts')}</h3>
          </div>
          <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setShortcutsOpen(false)}>
            <X size={14} />
          </button>
        </div>
        <div style={{ padding: '14px 18px', display: 'flex', flexDirection: 'column', gap: 8 }}>
          {[
            [kbdShortcut, t('Buscar ou ir para qualquer tela', 'Search or jump to any screen')],
            ['1 · 2 · 3', t('Alternar Agora · Fluxo · Saúde', 'Switch Now · Flow · Health')],
            [IS_MAC ? '⌘↵' : 'Ctrl ↵', t('Enviar formulário ou aplicar mudança', 'Submit form or apply change')],
            ['Esc', t('Fechar janela ou menu aberto', 'Close open dialog or menu')],
            ['?', t('Mostrar ou ocultar estes atalhos', 'Toggle this cheat sheet')],
          ].map(([k, desc]) => (
            <div key={k} style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 12, padding: '6px 0', borderBottom: '1px solid var(--eq-line)' }}>
              <span style={{ fontSize: 13, color: 'var(--eq-ink-2)' }}>{desc}</span>
              <kbd className="mono" style={{ fontSize: 11.5, padding: '2px 7px', borderRadius: 6, background: 'var(--eq-subtle)', border: '1px solid var(--eq-line-strong)', color: 'var(--eq-ink-1)', whiteSpace: 'nowrap' }}>
                {k}
              </kbd>
            </div>
          ))}
        </div>
      </Overlay>

      {toast &&
        createPortal(
          <div className="st-toast" role="status" aria-live="polite">
            <span>{toast.msg}</span>
            {toast.action && (
              <button
                type="button"
                className="st-toast-btn"
                onClick={() => {
                  const act = toast.action;
                  setToast(null);
                  act?.onClick();
                }}
              >
                {toast.action.label}
              </button>
            )}
          </div>,
          document.body
        )}
    </div>
  );
}
