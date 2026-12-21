import { useEffect, useMemo, useRef, useState } from 'react';
import {
  Activity,
  Brain,
  Check,
  Copy,
  Cpu,
  FileText,
  Layers,
  Lock,
  Mail,
  Pencil,
  Play,
  Plus,
  Send,
  Sparkles,
  Terminal,
  Trash2,
  X,
  Zap,
} from 'lucide-react';
import {
  ActiveEconomyStatus,
  AdaptiveDashboard,
  api,
  fmtCronHuman,
  fmtMoney,
  fmtTime,
  fmtTokens,
  LiveTopologySnapshot,
  MissionNode,
  MissionTemplate,
  MissionWithNodes,
  OrchestratorOverview,
  ProjectNote,
  ScheduledTask,
  SessionHandoff,
  SetupStatus,
  TaskRun,
  TopologyProviderNode,
  WorkOrder,
  WorkOrderDiagnostics,
  WorkOrdersDiagnosticsSummary,
  WorkOrderStep,
} from '../api';
import type { CoordinateIntent, ShowToastFn } from '../App';
import { fetchCached, getCached, invalidateCachedPrefix } from '../cache';
import { MasterRelayPanel } from '../components/MasterRelayPanel';
import { Overlay } from '../components/Overlay';
import { useLocale } from '../i18n';
import {
  extractTaskFailureReason,
  isProviderQuotaExhausted,
  localizeGpuAction,
  localizeProjectName,
  localizeProviderText,
  localizeRecentJobStatus,
  localizeRecentJobTitle,
  localizeRelativeAge,
  localizeResetDay,
  localizeReviewKindLabel,
  matchesProjectScope,
  platformCopyShortcut,
  platformSubmitShortcut,
  ProjectScope,
  providerName,
  resolveProviderQuotaSnapshot,
  runDisplayTitle,
  runLaneLabel,
  runVerdict,
  summarizeRunFailure,
} from '../selectors';

interface Props {
  refreshTick: number;
  setup?: SetupStatus | null;
  projectScope?: ProjectScope | null;
  requestedSub?: 'map' | 'runs' | 'automations' | null;
  requestedRunId?: string | null;
  onClearRequestedFlow?: () => void;
  requestedDispatchOpen?: boolean;
  onClearRequestedDispatch?: () => void;
  onOpenMemory?: () => void;
  coordIntent?: CoordinateIntent | null;
  onClearCoordIntent?: () => void;
  onRefresh: () => void;
  onToast: ShowToastFn;
}

const ENGINE_META: Record<string, { label: string; color: string }> = {
  claude: { label: 'Claude', color: 'var(--eq-claude)' },
  codex: { label: 'Codex', color: 'var(--eq-codex)' },
  gemini: { label: 'Antigravity', color: 'var(--eq-gemini)' },
  local: { label: 'Local GPU', color: 'var(--eq-local)' },
};

function statusLabel(s: string, en = false) {
  if (s === 'done') return en ? 'Done' : 'Concluída';
  if (s === 'running') return en ? 'Running' : 'Rodando';
  if (s === 'failed') return en ? 'Failed' : 'Falhou';
  if (s === 'ready') return en ? 'Ready' : 'Pronta';
  return en ? 'Waiting' : 'Aguardando';
}

function fmtRunDuration(ms: number, en: boolean): string {
  const totalSec = Math.max(0, Math.round(ms / 1000));
  if (totalSec < 60) {
    return `${(ms / 1000).toFixed(totalSec < 10 ? 1 : 0)}s`;
  }
  const mins = Math.floor(totalSec / 60);
  const secs = totalSec % 60;
  return en ? `${mins} min ${secs} s` : `${mins} min ${secs} s`;
}

function fmtClockTime(iso: string, en: boolean): string {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return fmtTime(iso);
  return d.toLocaleTimeString(en ? 'en-US' : 'pt-BR', { hour: '2-digit', minute: '2-digit' });
}

interface DiffFileSection {
  file: string;
  added: number;
  removed: number;
  isBinary?: boolean;
  lines: Array<{ kind: 'add' | 'del' | 'hunk' | 'meta' | 'ctx'; text: string }>;
}

function classifyWorkOrderFailureBucket(wo: WorkOrder): string | null {
  if (wo.status !== 'failed') return null;
  const err = (wo.error || '').toLowerCase();
  const sum = (wo.summary || '').toLowerCase();
  if (
    err.includes('failed calling local llm') ||
    err.includes('http timeout') ||
    err.includes('conexão recusada') ||
    err.includes('http 409') ||
    err.includes('http 5')
  ) {
    return 'llm_http_error';
  }
  if (
    err.includes('sla local') ||
    err.includes('tempo limite') ||
    err.includes('timed out') ||
    err.includes('timeout')
  ) {
    return 'sla_timeout';
  }
  if (err.includes('wddm') || err.includes('vram guard')) return 'wddm_vram_guard';
  if (err.includes('daemon foi reiniciado')) return 'daemon_restart';
  if (
    err.includes('completeness gate') ||
    err.includes('arquivos obrigatórios') ||
    err.includes('required file')
  ) {
    return 'completeness_gate';
  }
  if (
    err.includes('sem alterar nenhum arquivo') ||
    err.includes('git_diff vazio') ||
    err.includes('no file edits')
  ) {
    return 'no_edits';
  }
  if (
    wo.verify_passed === false ||
    err.includes('verification failed') ||
    sum.includes('verification failed')
  ) {
    return 'verify_failed';
  }
  return 'other';
}

function stripInlineMarkdown(s: string): string {
  return s
    .replace(/^```[^\n]*$/gm, '')
    .replace(/^#{1,6}\s+/gm, '')
    .replace(/\*\*/g, '')
    .replace(/`/g, '')
    .replace(/\n{3,}/g, '\n\n')
    .trim();
}

function parseUnifiedDiff(raw: string): DiffFileSection[] {
  const allLines = raw.split('\n');
  const sections: DiffFileSection[] = [];
  let current: DiffFileSection | null = null;

  const ensureSection = (name: string) => {
    current = { file: name, added: 0, removed: 0, lines: [] };
    sections.push(current);
  };

  for (const ln of allLines) {
    if (ln.startsWith('diff --git ')) {
      const m = ln.match(/^diff --git a\/(.+?) b\/(.+)$/);
      ensureSection(m ? m[2] : ln.replace(/^diff --git /, ''));
      continue;
    }
    if (!current) {
      if (ln.startsWith('+++ ')) {
        const cleaned = ln.slice(4).replace(/^b\//, '').trim();
        ensureSection(cleaned || 'changes');
        current!.lines.push({ kind: 'meta', text: ln });
        continue;
      }
      if (!ln.trim()) continue;
      ensureSection('changes');
    }
    if (ln.startsWith('GIT binary patch') || ln.startsWith('Binary files ')) {
      if (!current!.isBinary) {
        current!.isBinary = true;
        current!.lines.push({ kind: 'meta', text: 'Binary file changed — preview omitted' });
      }
      continue;
    }
    if (current!.isBinary) {
      continue;
    }
    if (
      ln.startsWith('index ') ||
      ln.startsWith('--- ') ||
      ln.startsWith('+++ ') ||
      ln.startsWith('new file mode') ||
      ln.startsWith('deleted file mode') ||
      ln.startsWith('old mode') ||
      ln.startsWith('new mode')
    ) {
      current!.lines.push({ kind: 'meta', text: ln });
    } else if (ln.startsWith('@@')) {
      current!.lines.push({ kind: 'hunk', text: ln });
    } else if (ln.startsWith('+')) {
      current!.added += 1;
      current!.lines.push({ kind: 'add', text: ln });
    } else if (ln.startsWith('-')) {
      current!.removed += 1;
      current!.lines.push({ kind: 'del', text: ln });
    } else {
      current!.lines.push({ kind: 'ctx', text: ln });
    }
  }
  return sections;
}

function verdictPillTone(tone: 'ok' | 'live' | 'need' | 'fail' | 'quiet'): string {
  if (tone === 'ok') return 'green';
  if (tone === 'live') return 'blue';
  if (tone === 'need') return 'amber';
  if (tone === 'fail') return 'red';
  return 'gray';
}

function readFlowSession(key: string, fallback: string): string {
  try {
    const v = sessionStorage.getItem(key);
    return v ?? fallback;
  } catch {
    return fallback;
  }
}

function writeFlowSession(key: string, val: string) {
  try {
    if (!val) sessionStorage.removeItem(key);
    else sessionStorage.setItem(key, val);
  } catch {
    /* ignore */
  }
}

function repoBaseName(path: string | null | undefined): string {
  if (!path) return '';
  const cleaned = path.replace(/[\\/]+$/, '');
  const parts = cleaned.split(/[\\/]/);
  return parts[parts.length - 1] || cleaned;
}

function localizeBuiltinTemplate(tpl: MissionTemplate, isEn: boolean): { name: string; description: string } {
  if (!isEn) return { name: tpl.name, description: tpl.description };
  switch (tpl.id) {
    case 'tpl_squad_feature':
      return {
        name: 'Full Feature Squad',
        description:
          'Claude designs the architecture, your local GPU writes isolated unit tests at $0, and Codex polishes the final diff.',
      };
    case 'tpl_bug_hunt':
      return {
        name: 'Surgical Bug Hunt',
        description:
          'Local GPU compresses logs and isolates the bug, Claude fixes the root cause, and your local GPU adds a regression test.',
      };
    case 'tpl_pr_audit':
      return {
        name: 'PR & Security Audit',
        description:
          'Cross-review between Codex and Antigravity, with a concise prioritized checklist synthesized on your local GPU.',
      };
    case 'tpl_safe_refactor':
      return {
        name: 'Safe Refactor',
        description:
          'First locks down current behavior with characterization tests on your local GPU, then Codex refactors cleanly.',
      };
    default:
      return { name: tpl.name, description: tpl.description };
  }
}

export function FlowView({
  refreshTick,
  setup: setupProp,
  projectScope,
  requestedSub,
  requestedRunId,
  onClearRequestedFlow,
  requestedDispatchOpen,
  onClearRequestedDispatch,
  onOpenMemory,
  coordIntent,
  onClearCoordIntent,
  onRefresh,
  onToast,
}: Props) {
  const { t, tn, locale } = useLocale();
  const isEn = locale === 'en';
  const setup = setupProp ?? getCached<SetupStatus>('setup:status');
  const [expandedMsgs, setExpandedMsgs] = useState<Record<string, boolean>>({});
  const [sub, setSub] = useState<'map' | 'runs' | 'automations'>(() => {
    const saved = readFlowSession('eqx:flow:sub', 'map');
    return saved === 'runs' || saved === 'automations' ? saved : 'map';
  });
  const [hubHandoffs, setHubHandoffs] = useState<SessionHandoff[]>([]);
  const [showAllHandoffs, setShowAllHandoffs] = useState(false);
  const [showAllHubMsgs, setShowAllHubMsgs] = useState(false);
  const [confirmDeleteMissionId, setConfirmDeleteMissionId] = useState<string | null>(null);
  const [deletingMissionId, setDeletingMissionId] = useState<string | null>(null);
  const cancelDeleteBtnRef = useRef<HTMLButtonElement | null>(null);
  const [markingAllRead, setMarkingAllRead] = useState(false);
  const [runsStatus, setRunsStatus] = useState<'loading' | 'ready' | 'error'>(() =>
    getCached('work_orders') ? 'ready' : 'loading'
  );
  const [orch, setOrch] = useState<OrchestratorOverview | null>(() => getCached('orch'));
  const [templates, setTemplates] = useState<MissionTemplate[]>(
    () => getCached<{ items: MissionTemplate[] }>('templates')?.items ?? []
  );
  const [tasks, setTasks] = useState<ScheduledTask[]>(
    () => getCached<{ tasks: ScheduledTask[]; runs?: TaskRun[] }>('tasks')?.tasks ?? []
  );
  const [taskRuns, setTaskRuns] = useState<TaskRun[]>(
    () => getCached<{ tasks: ScheduledTask[]; runs?: TaskRun[] }>('tasks')?.runs ?? []
  );
  const [taskRunsById, setTaskRunsById] = useState<Record<string, TaskRun[]>>({});
  const [taskRunsLoadingId, setTaskRunsLoadingId] = useState<string | null>(null);
  const [expandedTaskLogsId, setExpandedTaskLogsId] = useState<string | null>(null);
  const [confirmDeleteTaskId, setConfirmDeleteTaskId] = useState<string | null>(null);
  const confirmDeleteCancelRef = useRef<HTMLButtonElement>(null);
  // P2-09: Per-task Set so starting A -> B -> A can never double-fire a running routine!
  const [runningTaskIds, setRunningTaskIds] = useState<Set<string>>(() => new Set());
  // P1-15: Real AdaptiveDashboard state so Dispatch quota guard NEVER fails open with `null`!
  const [adaptive, setAdaptive] = useState<AdaptiveDashboard | null>(() => getCached('adaptive'));

  // Cycle 3 + P1-16/17/18: Exact scheduler contract (`t0_script | t1_local | t2_hybrid | t3_frontier`,
  // `always | failed_only`, preserved `escalate_provider`, strict command vs prompt validation).
  const [routineModalOpen, setRoutineModalOpen] = useState(false);
  const [editingTaskId, setEditingTaskId] = useState<string | null>(null);
  const [rtName, setRtName] = useState('');
  const [rtDesc, setRtDesc] = useState('');
  const [rtSchedule, setRtSchedule] = useState('0 9 * * *');
  const [rtTier, setRtTier] = useState<'t0_script' | 't1_local' | 't2_hybrid' | 't3_frontier'>('t1_local');
  const [rtProvider, setRtProvider] = useState<'script' | 'local' | 'codex' | 'claude' | 'gemini'>('local');
  const [rtEscalate, setRtEscalate] = useState<string>('');
  const [rtCommand, setRtCommand] = useState('');
  const [rtPrompt, setRtPrompt] = useState('');
  const [rtRepo, setRtRepo] = useState('');
  const [rtNotify, setRtNotify] = useState<'always' | 'failed_only'>('failed_only');
  const [savingRoutine, setSavingRoutine] = useState(false);

  // Cycle 3: Promoted Dispatch Session Modal state (top-level Flow action, outside Automations!)
  const [dispatchOpen, setDispatchOpen] = useState(false);
  const [dpTarget, setDpTarget] = useState<'gemini' | 'codex' | 'claude' | 'local'>('codex');
  const [dpModel, setDpModel] = useState('gpt-6.3-astra');
  const [dpRepo, setDpRepo] = useState('');
  const [dpTitle, setDpTitle] = useState('');
  const [dpPrompt, setDpPrompt] = useState('');
  const [dpKeepListening, setDpKeepListening] = useState(true);
  const [dispatching, setDispatching] = useState(false);

  // Cycle 3: Visible Copy Fallback Modal for blocked clipboard contexts
  const [copyFallback, setCopyFallback] = useState<{ title: string; text: string } | null>(null);
  const copyFallbackRef = useRef<HTMLTextAreaElement>(null);
  const [workOrders, setWorkOrders] = useState<WorkOrder[]>(
    () => getCached<{ items: WorkOrder[] }>('work_orders')?.items ?? []
  );
  const [runsTotal, setRunsTotal] = useState<number | null>(
    () => getCached<{ items: WorkOrder[]; total?: number }>('work_orders')?.total ?? null
  );
  const [runsHasMore, setRunsHasMore] = useState<boolean>(() => {
    const cached = getCached<{ items: WorkOrder[]; total?: number; has_more?: boolean }>('work_orders');
    if (!cached) return false;
    return Boolean(cached.has_more ?? ((cached.total ?? 0) > cached.items.length));
  });
  const [runsLoadingMore, setRunsLoadingMore] = useState(false);
  const [topology, setTopology] = useState<LiveTopologySnapshot | null>(() => getCached('topology'));
  const [activeMissionId, setActiveMissionId] = useState<string | null>(null);
  const [inspectedProvider, setInspectedProvider] = useState<string | null>(null);
  const [hubDrawerOpen, setHubDrawerOpen] = useState(false);
  const [gpuInspectorOpen, setGpuInspectorOpen] = useState(false);
  const [selectedWoId, setSelectedWoId] = useState<string | null>(null);
  const [showAllDiff, setShowAllDiff] = useState(false);
  const [fullDiffByWoId, setFullDiffByWoId] = useState<
    Record<
      string,
      {
        full_diff: string;
        complete: boolean;
        total_bytes: number;
        hash_matches: boolean | null;
        source: string;
      }
    >
  >({});
  const [fullDiffLoadingId, setFullDiffLoadingId] = useState<string | null>(null);
  const [runsDiag, setRunsDiag] = useState<WorkOrdersDiagnosticsSummary | null>(null);
  const [runBucketFilter, setRunBucketFilter] = useState<string | null>(() => {
    const saved = readFlowSession('eqx:flow:bucket', '');
    return saved || null;
  });
  const [runSearch, setRunSearch] = useState(() => readFlowSession('eqx:flow:search', ''));
  const [activeEcon, setActiveEcon] = useState<ActiveEconomyStatus | null>(() => getCached('active_economy'));
  const [requestingWork, setRequestingWork] = useState(false);
  const [woDetailById, setWoDetailById] = useState<
    Record<string, { steps: WorkOrderStep[]; diagnostics?: WorkOrderDiagnostics; error?: string }>
  >({});
  const woDetailSeqRef = useRef<Record<string, number>>({});
  const woInitialLoadRef = useRef<{ id: string; token: number } | null>(null);
  const woInitialLoadTokenRef = useRef(0);
  const [woLoadNonce, setWoLoadNonce] = useState(0);
  const [woDetailLoadingId, setWoDetailLoadingId] = useState<string | null>(null);

  // M12-07 + P1-06 + R2-P1-09: Keep selected run pinned across concurrent list refreshes AND
  // updated on every `workOrderGet`, `apply`, `escalate`, and SSE refresh so it never closes or goes stale!
  const [pinnedSelectedWo, setPinnedSelectedWo] = useState<WorkOrder | null>(null);
  const pinnedSelectedWoRef = useRef<WorkOrder | null>(null);
  pinnedSelectedWoRef.current = pinnedSelectedWo;
  const workOrdersRef = useRef<WorkOrder[]>(workOrders);
  workOrdersRef.current = workOrders;
  const selectedWo: WorkOrder | null = useMemo(() => {
    if (!selectedWoId) return null;
    const found =
      workOrders.find((w) => w.id === selectedWoId) ??
      (pinnedSelectedWo?.id === selectedWoId ? pinnedSelectedWo : null);
    if (!found) return null;
    if (projectScope) {
      const repoTail = found.repo_path
        ? found.repo_path.replace(/\\/g, '/').replace(/\/+$/, '').split('/').pop()
        : null;
      if (!matchesProjectScope({ repoPath: found.repo_path, project: repoTail }, projectScope)) {
        return null;
      }
    }
    return found;
  }, [workOrders, pinnedSelectedWo, selectedWoId, projectScope]);

  // Keep `pinnedSelectedWo` synced whenever the active run appears in `workOrders`
  useEffect(() => {
    if (!selectedWoId) {
      setPinnedSelectedWo(null);
      return;
    }
    const inList = workOrders.find((w) => w.id === selectedWoId);
    if (inList) setPinnedSelectedWo(inList);
  }, [selectedWoId, workOrders]);

  // P2-08: Transfer focus to Cancel when Delete confirmation appears & reset on projectScope change
  useEffect(() => {
    if (confirmDeleteTaskId) {
      confirmDeleteCancelRef.current?.focus();
    }
  }, [confirmDeleteTaskId]);
  useEffect(() => {
    setConfirmDeleteTaskId(null);
  }, [projectScope?.key]);
  const [woPendingById, setWoPendingById] = useState<Record<string, 'apply' | 'send'>>({});
  const woOpRef = useRef(0);
  const selectedWoIdRef = useRef<string | null>(null);
  const subRef = useRef(sub);
  useEffect(() => {
    subRef.current = sub;
    writeFlowSession('eqx:flow:sub', sub);
  }, [sub]);
  useEffect(() => {
    writeFlowSession('eqx:flow:bucket', runBucketFilter ?? '');
  }, [runBucketFilter]);
  useEffect(() => {
    writeFlowSession('eqx:flow:search', runSearch);
  }, [runSearch]);
  useEffect(() => {
    if (!hubDrawerOpen) return;
    let cancelled = false;
    api
      .handoffsList()
      .then((res) => {
        if (!cancelled) {
          setHubHandoffs((res.items ?? []).filter((h) => h.status !== 'completed'));
        }
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [hubDrawerOpen, refreshTick]);
  useEffect(() => {
    setConfirmDeleteMissionId(null);
  }, [activeMissionId]);
  useEffect(() => {
    if (confirmDeleteMissionId) {
      requestAnimationFrame(() => cancelDeleteBtnRef.current?.focus());
    }
  }, [confirmDeleteMissionId]);
  useEffect(() => {
    selectedWoIdRef.current = selectedWoId;
    setShowAllDiff(false);
    if (!selectedWoId) {
      woInitialLoadRef.current = null;
      return;
    }
    let cancelled = false;
    const targetId = selectedWoId;
    const seq = (woDetailSeqRef.current[targetId] ?? 0) + 1;
    woDetailSeqRef.current[targetId] = seq;
    const loadToken = ++woInitialLoadTokenRef.current;
    woInitialLoadRef.current = { id: targetId, token: loadToken };
    setWoDetailLoadingId(targetId);
    api
      .workOrderGet(targetId)
      .then((res) => {
        if (cancelled || woDetailSeqRef.current[targetId] !== seq) return;
        if (res.work_order) {
          setPinnedSelectedWo((cur) =>
            selectedWoIdRef.current === res.work_order.id ? res.work_order : cur
          );
          // R5-P2: Update in-place if already in the paginated slice, NEVER prepend absent runs
          // (which would inflate `workOrders.length` and skip an entry on the next offset page!).
          setWorkOrders((prev) =>
            prev.map((w) => (w.id === res.work_order.id ? res.work_order : w))
          );
        } else {
          setSelectedWoId((cur) => (cur === targetId ? null : cur));
          onToast(t('Execução não encontrada.', 'Run not found.'));
        }
        setWoDetailById((prev) => ({
          ...prev,
          [targetId]: { steps: res.steps ?? [], diagnostics: res.diagnostics },
        }));
      })
      .catch((err) => {
        if (cancelled || woDetailSeqRef.current[targetId] !== seq) return;
        const msg = err instanceof Error ? err.message : t('Não foi possível carregar essa execução.', 'Could not load that run.');
        setWoDetailById((prev) => ({
          ...prev,
          [targetId]: {
            steps: prev[targetId]?.steps ?? [],
            diagnostics: prev[targetId]?.diagnostics,
            error: msg,
          },
        }));
        if (
          pinnedSelectedWoRef.current?.id !== targetId &&
          !workOrdersRef.current.some((w) => w.id === targetId)
        ) {
          setSelectedWoId((cur) => (cur === targetId ? null : cur));
        }
        onToast(msg);
      })
      .finally(() => {
        // R6-P1: Clear by `loadToken` (independent of `woDetailSeqRef`) so an Apply/Escalate
        // sequence bump can NEVER permanently stick `woInitialLoadRef`!
        if (woInitialLoadRef.current?.token === loadToken) {
          woInitialLoadRef.current = null;
        }
        if (!cancelled) setWoDetailLoadingId((cur) => (cur === targetId ? null : cur));
      });
    return () => {
      cancelled = true;
      if (woInitialLoadRef.current?.token === loadToken) {
        woInitialLoadRef.current = null;
      }
    };
  }, [selectedWoId, woLoadNonce]);

  const flowDebounceRef = useRef<number | null>(null);
  const lastRefreshTickRef = useRef(refreshTick);
  const [busy, setBusy] = useState<string | null>(null);

  // Popovers & Drawers (all rendered through <Overlay>)
  const [partiturasOpen, setPartiturasOpen] = useState(false);
  const [selectedTpl, setSelectedTpl] = useState<MissionTemplate | null>(null);
  const [tplRepo, setTplRepo] = useState('');
  const [tplGoal, setTplGoal] = useState('');

  const [newMissionOpen, setNewMissionOpen] = useState(false);
  const [mTitle, setMTitle] = useState('');
  const [mRepo, setMRepo] = useState('');
  const [mObj, setMObj] = useState('');

  const [leaseModal, setLeaseModal] = useState(false);
  const leaseModalGenRef = useRef(0);
  const leaseReqGenRef = useRef(0);
  const [lRepo, setLRepo] = useState('');
  const [lFiles, setLFiles] = useState('');
  const [lProvider, setLProvider] = useState('claude');
  const [lPreviewPaths, setLPreviewPaths] = useState<string[]>([]);
  const [lSelectedFiles, setLSelectedFiles] = useState<string[]>([]);
  const [lUnsupportedPaths, setLUnsupportedPaths] = useState<string[]>([]);
  const [lGitStatusUnavailable, setLGitStatusUnavailable] = useState(false);
  const [lCoordinationRecorded, setLCoordinationRecorded] = useState(false);

  // L14-01 + L15-01 + M16-07 + M17-04 + L18-03: Keep structured `string[]` selections verbatim
  // (never split on commas, never trim leading/trailing spaces, never silently drop long paths!).
  // Any unsupported preview entry (empty, control newline/NUL, or > 512 chars) is reported explicitly.
  useEffect(() => {
    if (!coordIntent) return;
    leaseModalGenRef.current += 1;
    setSub('map');
    setLRepo(coordIntent.repoPath || '');
    if (coordIntent.provider && ['claude', 'codex', 'gemini'].includes(coordIntent.provider)) {
      setLProvider(coordIntent.provider);
    }
    const valid: string[] = [];
    const unsupported: string[] = [];
    const seenValid = new Set<string>();
    const seenUnsupported = new Set<string>();
    if (Array.isArray(coordIntent.filesPreview)) {
      for (const raw of coordIntent.filesPreview) {
        if (typeof raw !== 'string') continue;
        const isUnsupported = raw.length === 0 || raw.length > 512 || /[\r\n\0]/.test(raw);
        if (isUnsupported) {
          if (!seenUnsupported.has(raw)) {
            seenUnsupported.add(raw);
            unsupported.push(raw);
          }
        } else if (!seenValid.has(raw)) {
          seenValid.add(raw);
          valid.push(raw);
        }
      }
    }
    setLPreviewPaths(valid);
    setLSelectedFiles(valid);
    setLUnsupportedPaths(unsupported);
    setLGitStatusUnavailable(Boolean(coordIntent.gitStatusUnavailable));
    setLCoordinationRecorded(Boolean(coordIntent.coordinationRecorded));
    setLFiles('');
    setLeaseModal(true);
    onClearCoordIntent?.();
  }, [coordIntent, onClearCoordIntent]);

  const [msgModal, setMsgModal] = useState(false);
  const [msgFrom, setMsgFrom] = useState('claude');
  const [msgTo, setMsgTo] = useState('codex');
  const [msgSubj, setMsgSubj] = useState('');
  const [msgBody, setMsgBody] = useState('');

  const [notesDrawer, setNotesDrawer] = useState(false);
  const [notesRepo, setNotesRepo] = useState('');
  // `null` = repo not loaded or load failed (blocks Save/Delete against wrong/global directory — R3-P1-08!)
  const [loadedNotesRepo, setLoadedNotesRepo] = useState<string | null>(null);
  const [notesError, setNotesError] = useState<string | null>(null);
  const [notes, setNotes] = useState<ProjectNote[]>([]);
  const [editNoteName, setEditNoteName] = useState('');
  const [editNoteContent, setEditNoteContent] = useState('');
  const [editNoteRepo, setEditNoteRepo] = useState('');
  const notesSeqRef = useRef(0);
  const activeNotesRepoRef = useRef('');
  activeNotesRepoRef.current = notesRepo.trim();

  const [selectedNode, setSelectedNode] = useState<MissionNode | null>(null);

  // M47-01: Per-resource monotonic ordering guards shared across loadAll, SSE loadTopology,
  // and refreshWorkOrders so independent writers can NEVER overwrite a newer snapshot!
  const orchSeqRef = useRef(0);
  const topoSeqRef = useRef(0);
  const tasksSeqRef = useRef(0);
  const woSeqRef = useRef(0);

  async function loadTopology(force = false) {
    const seq = ++topoSeqRef.current;
    try {
      const snap = await fetchCached('topology', () => api.orchestratorTopology(), {
        maxAgeMs: 6_000,
        force,
      });
      if (seq !== topoSeqRef.current) return;
      setTopology(snap);
    } catch {
      // keep existing snapshot
    }
  }

  async function refreshWorkOrders(force = false, limit = 30) {
    const seq = ++woSeqRef.current;
    setRunsStatus((cur) => (cur === 'ready' && workOrders.length > 0 ? 'ready' : 'loading'));
    let wos: { items: WorkOrder[]; total?: number; has_more?: boolean } | null = null;
    try {
      wos = await fetchCached('work_orders', () => api.workOrdersList(limit, 0), {
        maxAgeMs: 20_000,
        force,
      });
    } catch {
      if (seq === woSeqRef.current) {
        setRunsStatus((cur) => (cur === 'ready' && workOrders.length > 0 ? 'ready' : 'error'));
      }
      return;
    }
    if (!wos || seq !== woSeqRef.current) return;
    setRunsStatus('ready');
    setWorkOrders((prev) => {
      if (prev.length <= wos.items.length || limit > 30) return wos.items;
      const freshById = new Map(wos.items.map((w) => [w.id, w]));
      const tail = prev.filter((w) => !freshById.has(w.id));
      return [...wos.items, ...tail];
    });
    const total = wos.total ?? wos.items.length;
    setRunsTotal(total);
    setRunsHasMore((prevHasMore) => {
      const serverMore = Boolean(wos.has_more ?? total > wos.items.length);
      return serverMore || prevHasMore;
    });
    fetchCached('work_orders_diag_50', () => api.workOrdersDiagnostics(50), {
      maxAgeMs: 20_000,
      force,
    })
      .then((d) => {
        if (seq === woSeqRef.current && d) setRunsDiag(d);
      })
      .catch(() => {});
    fetchCached('active_economy', () => api.activeEconomyStatus(), {
      maxAgeMs: 15_000,
      force,
    })
      .then((ae) => {
        if (seq === woSeqRef.current && ae) setActiveEcon(ae);
      })
      .catch(() => {});
  }

  async function handleRequestWorkNow() {
    if (requestingWork) return;
    setRequestingWork(true);
    try {
      const res = await api.activeEconomyTrigger(false);
      onToast(
        res?.code === 'active_economy_shadow_triggered'
          ? t('Uso da GPU ociosa acionado com revisão local automática.', 'Idle GPU check triggered with automatic local review.')
          : t('Pedido de trabalho enviado às IAs ativas.', 'Work request sent to active AIs.')
      );
      window.setTimeout(() => refreshWorkOrders(true, Math.max(30, workOrders.length || 30)), 1200);
    } catch (err) {
      onToast(
        err instanceof Error
          ? err.message
          : t('Falha ao pedir trabalho às IAs.', 'Failed to request work from AIs.')
      );
    } finally {
      setRequestingWork(false);
    }
  }

  async function handleLoadMoreRuns() {
    if (runsLoadingMore || !runsHasMore) return;
    setRunsLoadingMore(true);
    try {
      const next = await api.workOrdersList(30, workOrders.length);
      setWorkOrders((prev) => {
        const seen = new Set(prev.map((w) => w.id));
        const merged = [...prev, ...next.items.filter((w) => !seen.has(w.id))];
        const total = next.total ?? merged.length;
        setRunsTotal(total);
        setRunsHasMore(Boolean(next.has_more ?? merged.length < total));
        return merged;
      });
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Falha ao carregar mais execuções.', 'Failed to load more runs.'));
    } finally {
      setRunsLoadingMore(false);
    }
  }

  const fullDiffKey = (wo: WorkOrder) =>
    `${wo.id}:${wo.status}:${wo.verified_patch_sha256 ?? ''}:${wo.git_diff?.length ?? 0}`;

  async function handleLoadFullDiff(wo: WorkOrder) {
    const k = fullDiffKey(wo);
    if (fullDiffLoadingId === k) return;
    setFullDiffLoadingId(k);
    try {
      const res = await api.workOrderFullDiff(wo.id);
      setFullDiffByWoId((prev) => ({
        ...prev,
        [k]: {
          full_diff: res.full_diff,
          complete: res.complete,
          total_bytes: res.total_bytes,
          hash_matches: res.hash_matches,
          source: res.source,
        },
      }));
      setShowAllDiff(true);
    } catch (err) {
      onToast(
        err instanceof Error
          ? err.message
          : t('Falha ao carregar patch completo.', 'Failed to load full patch.')
      );
    } finally {
      setFullDiffLoadingId((cur) => (cur === k ? null : cur));
    }
  }

  async function loadAll(force = false) {
    const orchSeq = ++orchSeqRef.current;
    const topoSeq = ++topoSeqRef.current;
    // Keep default Map view strictly <= 2 requests; load runs & routines lazily when opened.
    const orchPromise = fetchCached('orch', () => api.orchestratorOverview(), {
      maxAgeMs: 20_000,
      force,
    })
      .then((o) => {
        if (o && orchSeq === orchSeqRef.current) setOrch(o);
      })
      .catch(() => {});
    const topoPromise = fetchCached('topology', () => api.orchestratorTopology(), {
      maxAgeMs: 6_000,
      force,
    })
      .then((topo) => {
        if (topo && topoSeq === topoSeqRef.current) setTopology(topo);
      })
      .catch(() => {});
    const adaptivePromise = fetchCached('adaptive', () => api.adaptiveDashboard(), {
      maxAgeMs: 20_000,
      force,
    })
      .then((ad) => {
        if (ad) setAdaptive(ad);
      })
      .catch(() => {});
    await Promise.all([orchPromise, topoPromise, adaptivePromise]);

    if (sub === 'automations') {
      const tasksSeq = ++tasksSeqRef.current;
      const tsk = await fetchCached('tasks', () => api.tasksList(), {
        maxAgeMs: 25_000,
        force,
      }).catch(() => null);
      if (tsk && tasksSeq === tasksSeqRef.current) {
        setTasks(tsk.tasks);
        setTaskRuns(tsk.runs ?? []);
      }
    } else if (sub === 'runs') {
      await refreshWorkOrders(force, Math.max(30, workOrders.length || 30));
    }
  }

  // Cycle 3 + P1-06 + R4 + R5: Respond to Ctrl+K Flow navigation & Run deep-links cleanly through
  // the single `woDetailSeqRef`-guarded `selectedWoId` loader; bumping `woLoadNonce` guarantees
  // retrying the exact same deep-link always triggers a fresh request!
  useEffect(() => {
    if (!requestedSub && !requestedRunId) return;
    if (requestedSub) setSub(requestedSub);
    if (requestedRunId) {
      setSelectedWoId(requestedRunId);
      setWoLoadNonce((n) => n + 1);
    }
    onClearRequestedFlow?.();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [requestedSub, requestedRunId]);

  const availableRepos = useMemo(
    () =>
      Array.from(
        new Map(
          [
            ...(projectScope?.repoPath ? [[projectScope.repoPath, { name: projectScope.name, path: projectScope.repoPath }] as const] : []),
            ...(topology?.providers ?? [])
              .flatMap((p) => p.sessions)
              .filter((s) => s.repo_path)
              .map((s) => [s.repo_path!, { name: s.project, path: s.repo_path! }] as const),
          ]
        ).values()
      ),
    [projectScope, topology]
  );

  // P1-15 + R2-P1-10: Fail-CLOSED provider eligibility (requires real `setup` connected === true
  // AND finite quota reading before enabling cloud providers; Local GPU is always eligible).
  function isDispatchProviderEligible(pid: 'codex' | 'claude' | 'gemini' | 'local'): boolean {
    if (pid === 'local') return true;
    if (!setup) return false;
    const connected =
      pid === 'codex'
        ? setup.codex_connected === true
        : pid === 'claude'
          ? setup.claude_connected === true
          : setup.gemini_connected === true;
    if (!connected) return false;
    const snap = resolveProviderQuotaSnapshot(pid, adaptive, topology);
    if (snap.usedPct === null) return false;
    return !isProviderQuotaExhausted(snap);
  }

  function pickEligibleDispatchCandidate(): { id: 'codex' | 'claude' | 'gemini' | 'local'; model: string } {
    const candidates: Array<{ id: 'codex' | 'claude' | 'gemini' | 'local'; model: string }> = [
      { id: 'codex', model: 'gpt-6.3-astra' },
      { id: 'claude', model: 'sonnet' },
      { id: 'gemini', model: 'gemini-4-neon-xhigh' },
      { id: 'local', model: '' },
    ];
    return candidates.find((c) => isDispatchProviderEligible(c.id)) ?? candidates[3];
  }

  function openDispatchComposer() {
    const preferredRepo = projectScope?.repoPath || availableRepos[0]?.path || '';
    if (preferredRepo) setDpRepo(preferredRepo);
    if (!isDispatchProviderEligible(dpTarget)) {
      const pick = pickEligibleDispatchCandidate();
      setDpTarget(pick.id);
      setDpModel(pick.model);
    }
    setDispatchOpen(true);
    // Ensure adaptive & topology are fresh while the modal is open
    fetchCached('adaptive', () => api.adaptiveDashboard(), { maxAgeMs: 15_000 })
      .then((ad) => {
        if (ad) setAdaptive(ad);
      })
      .catch(() => {});
  }

  // P1-15: Re-evaluate selected provider whenever topology/adaptive/setup arrives while modal is open!
  useEffect(() => {
    if (!dispatchOpen) return;
    if (!isDispatchProviderEligible(dpTarget)) {
      const pick = pickEligibleDispatchCandidate();
      setDpTarget(pick.id);
      setDpModel(pick.model);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [dispatchOpen, adaptive, topology, setup]);

  useEffect(() => {
    if (!requestedDispatchOpen) return;
    openDispatchComposer();
    onClearRequestedDispatch?.();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [requestedDispatchOpen]);

  function openRoutineModal(existing?: ScheduledTask) {
    if (existing) {
      setEditingTaskId(existing.id);
      setRtName(existing.name);
      setRtDesc(existing.description || '');
      setRtSchedule(existing.schedule || '0 9 * * *');
      const normalizedTier: 't0_script' | 't1_local' | 't2_hybrid' | 't3_frontier' =
        existing.tier === 't0_script'
          ? 't0_script'
          : existing.tier === 't2_hybrid'
            ? 't2_hybrid'
            : existing.tier === 't3_frontier' || existing.tier === 't2_frontier'
              ? 't3_frontier'
              : 't1_local';
      setRtTier(normalizedTier);
      setRtProvider(
        normalizedTier === 't0_script'
          ? 'script'
          : normalizedTier === 't1_local' || normalizedTier === 't2_hybrid'
            ? 'local'
            : existing.provider === 'claude' || existing.provider === 'codex' || existing.provider === 'gemini'
              ? existing.provider
              : 'codex'
      );
      setRtEscalate(existing.escalate_provider || '');
      setRtCommand(existing.command || '');
      setRtPrompt(existing.prompt || '');
      setRtRepo(existing.repo_path || '');
      setRtNotify(existing.notify_policy === 'always' ? 'always' : 'failed_only');
    } else {
      setEditingTaskId(null);
      setRtName('');
      setRtDesc('');
      setRtSchedule('0 9 * * *');
      setRtTier('t1_local');
      setRtProvider('local');
      setRtEscalate('');
      setRtCommand('');
      setRtPrompt('');
      setRtRepo(projectScope?.repoPath || availableRepos[0]?.path || '');
      setRtNotify('failed_only');
    }
    setRoutineModalOpen(true);
  }

  async function handleSaveRoutine(e: React.FormEvent) {
    e.preventDefault();
    if (!rtName.trim() || !rtSchedule.trim()) return;
    if (rtTier === 't0_script' && !rtCommand.trim()) {
      onToast(t('Informe o comando para a rotina de script.', 'Enter a shell command for this script routine.'));
      return;
    }
    // P1-18: All AI tiers (`t1_local`, `t2_hybrid`, `t3_frontier`) strictly require a prompt!
    if (rtTier !== 't0_script' && !rtPrompt.trim()) {
      onToast(
        t(
          'Informe a instrução (prompt) para rotinas de IA.',
          'Enter an AI instruction (prompt) for AI routines.'
        )
      );
      return;
    }
    const effectiveProvider =
      rtTier === 't0_script'
        ? 'script'
        : rtTier === 't1_local' || rtTier === 't2_hybrid'
          ? 'local'
          : rtProvider === 'script' || rtProvider === 'local'
            ? 'codex'
            : rtProvider;
    const effectiveEscalate =
      rtTier === 't0_script' || rtTier === 't2_hybrid' ? rtEscalate.trim() || null : null;
    setSavingRoutine(true);
    try {
      if (editingTaskId) {
        await api.taskUpdate(editingTaskId, {
          name: rtName.trim(),
          schedule: rtSchedule.trim(),
          notify_policy: rtNotify,
          tier: rtTier,
          provider: effectiveProvider,
          escalate_provider: effectiveEscalate,
          command: rtTier === 't0_script' ? rtCommand.trim() : undefined,
          prompt: rtTier !== 't0_script' ? rtPrompt.trim() : undefined,
          repo_path: rtRepo.trim() || undefined,
        });
        onToast(t(`Rotina "${rtName.trim()}" atualizada.`, `Routine "${rtName.trim()}" updated.`));
      } else {
        await api.taskCreate({
          name: rtName.trim(),
          description: rtDesc.trim(),
          tier: rtTier,
          provider: effectiveProvider,
          escalate_provider: effectiveEscalate || undefined,
          schedule: rtSchedule.trim(),
          enabled: true,
          notify_policy: rtNotify,
          command: rtTier === 't0_script' ? rtCommand.trim() : undefined,
          prompt: rtTier !== 't0_script' ? rtPrompt.trim() : undefined,
          repo_path: rtRepo.trim() || undefined,
        });
        onToast(t(`Rotina "${rtName.trim()}" criada.`, `Routine "${rtName.trim()}" created.`));
      }
      setRoutineModalOpen(false);
      invalidateCachedPrefix('tasks');
      await loadAll(true);
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao salvar rotina.', 'Could not save routine.'));
    } finally {
      setSavingRoutine(false);
    }
  }

  async function handleDispatchSession(e: React.FormEvent) {
    e.preventDefault();
    if (!dpRepo.trim() || !dpTitle.trim() || !dpPrompt.trim()) {
      onToast(t('Preencha pasta do repo, título e instruções.', 'Fill in repository path, title, and instructions.'));
      return;
    }
    if (!isDispatchProviderEligible(dpTarget)) {
      onToast(
        t(
          `${providerName(dpTarget, locale)} está indisponível ou no limite semanal — escolha outra IA ou GPU local.`,
          `${providerName(dpTarget, locale)} is disconnected or at its weekly limit — choose another AI or Local GPU.`
        )
      );
      return;
    }
    setDispatching(true);
    try {
      const res = await api.masterSpawnSession({
        target_provider: dpTarget,
        requested_by: 'dashboard',
        model: dpModel.trim() || undefined,
        repo_path: dpRepo.trim(),
        title: dpTitle.trim(),
        prompt: dpPrompt.trim(),
        keep_listening: dpKeepListening,
      });
      setDispatchOpen(false);
      setDpTitle('');
      setDpPrompt('');
      onToast(
        t(
          `Sessão ${res.id} despachada para ${providerName(res.target_provider, 'pt')}.`,
          `Session ${res.id} dispatched to ${providerName(res.target_provider, 'en')}.`
        )
      );
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Falha ao despachar sessão.', 'Failed to dispatch session.'));
    } finally {
      setDispatching(false);
    }
  }

  useEffect(() => {
    if (partiturasOpen && templates.length === 0) {
      fetchCached('templates', () => api.templatesList(), { maxAgeMs: 60_000 })
        .then((r) => setTemplates(r.items))
        .catch(() => {});
    }
  }, [partiturasOpen, templates.length]);

  useEffect(() => {
    const isActualRefresh = refreshTick !== lastRefreshTickRef.current;
    lastRefreshTickRef.current = refreshTick;
    loadAll(isActualRefresh);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [refreshTick, sub]);

  // Real-time SSE push updates for live topology, local GPU FIFO queue & active Runs drawer (M12-07 + M13-08)
  useEffect(() => {
    const onFlow = () => {
      if (flowDebounceRef.current) window.clearTimeout(flowDebounceRef.current);
      flowDebounceRef.current = window.setTimeout(() => {
        loadTopology(true);
        const curSelId = selectedWoIdRef.current;
        if (subRef.current === 'runs' || curSelId) {
          refreshWorkOrders(true, 30);
        }
        // M13-08 + R8 + R5 + R6: Atomically refresh selected work order, steps, AND diagnostics with version guard.
        // Never supersede an in-flight initial deep-link/open load (`woInitialLoadRef`) or swallow an
        // initial-load failure silently when the drawer is not yet open!
        if (curSelId && woInitialLoadRef.current?.id !== curSelId) {
          const seq = (woDetailSeqRef.current[curSelId] ?? 0) + 1;
          woDetailSeqRef.current[curSelId] = seq;
          api
            .workOrderGet(curSelId)
            .then((res) => {
              if (!res?.work_order || woDetailSeqRef.current[curSelId] !== seq) return;
              setPinnedSelectedWo((cur) =>
                selectedWoIdRef.current === res.work_order.id ? res.work_order : cur
              );
              setWorkOrders((prev) =>
                prev.map((w) => (w.id === res.work_order.id ? res.work_order : w))
              );
              setWoDetailById((prev) => ({
                ...prev,
                [curSelId]: { steps: res.steps ?? [], diagnostics: res.diagnostics },
              }));
            })
            .catch((err) => {
              if (woDetailSeqRef.current[curSelId] !== seq) return;
              if (
                pinnedSelectedWoRef.current?.id !== curSelId &&
                !workOrdersRef.current.some((w) => w.id === curSelId)
              ) {
                setSelectedWoId((cur) => (cur === curSelId ? null : cur));
                onToast(
                  err instanceof Error
                    ? err.message
                    : t('Não foi possível carregar essa execução.', 'Could not load that run.')
                );
              }
            });
        }
      }, 350);
    };
    window.addEventListener('equinox:flow', onFlow);
    return () => {
      window.removeEventListener('equinox:flow', onFlow);
      if (flowDebounceRef.current) window.clearTimeout(flowDebounceRef.current);
    };
  }, []);

  const activeMission: MissionWithNodes | null = useMemo(() => {
    if (!activeMissionId || !orch || orch.missions.length === 0) return null;
    return orch.missions.find((m) => m.mission.id === activeMissionId) ?? null;
  }, [orch, activeMissionId]);

  const inspectedProviderObj: TopologyProviderNode | null = useMemo(() => {
    if (!inspectedProvider || !topology) return null;
    return topology.providers.find((p) => p.provider === inspectedProvider) ?? null;
  }, [inspectedProvider, topology]);

  // R2-P1-11 + R3-P1-07 + R3-P1-08: Monotonic sequence guard + fail-closed error handling (never marks
  // a missing/failed repo as loaded, never lets a delayed Save/Delete from A clobber B's view/editor!).
  async function loadNotes(repo?: string, clearEditor = true) {
    const targetRepo = (repo ?? '').trim();
    const seq = ++notesSeqRef.current;
    setNotesError(null);
    if (clearEditor) {
      setLoadedNotesRepo(null);
      setNotes([]);
      setEditNoteName('');
      setEditNoteContent('');
      setEditNoteRepo('');
    }
    try {
      const r = await api.notesList(targetRepo || undefined);
      if (seq !== notesSeqRef.current) return;
      setLoadedNotesRepo(targetRepo);
      setEditNoteRepo(targetRepo);
      setNotes(r.items);
      setNotesError(null);
    } catch (err) {
      if (seq !== notesSeqRef.current) return;
      setLoadedNotesRepo(null);
      setEditNoteRepo('');
      setNotes([]);
      setNotesError(
        err instanceof Error
          ? err.message
          : t('Não foi possível abrir as notas desta pasta.', 'Could not open notes for this repository.')
      );
    }
  }

  // P2-12 + R2-P1-11: Honor active global projectScope & isolate editor per repository
  function openNotesDrawer() {
    const defaultRepo = projectScope?.repoPath || activeMission?.mission.repo_path || notesRepo;
    setNotesRepo(defaultRepo);
    activeNotesRepoRef.current = defaultRepo.trim();
    setNotesDrawer(true);
    void loadNotes(defaultRepo, true);
  }

  async function handleSaveNote(e: React.FormEvent) {
    e.preventDefault();
    if (!editNoteName.trim()) return;
    if (loadedNotesRepo === null || notesRepo.trim() !== loadedNotesRepo) {
      onToast(
        t(
          'Clique em Abrir para carregar uma pasta válida antes de salvar.',
          'Click Open to load a valid repository before saving.'
        )
      );
      return;
    }
    const targetRepo = loadedNotesRepo;
    const startSeq = notesSeqRef.current;
    const noteName = editNoteName.trim();
    const noteBody = editNoteContent;
    setBusy('note');
    try {
      await api.noteSave({
        repo_path: targetRepo || undefined,
        name: noteName,
        content: noteBody,
      });
      onToast(
        t(
          `Nota ${noteName}.md salva em disco.`,
          `Saved ${noteName}.md to disk.`
        )
      );
      // R3-P1-07: Only refresh list if user hasn't navigated to a different repo while Save was in flight!
      if (notesSeqRef.current === startSeq && activeNotesRepoRef.current === targetRepo) {
        await loadNotes(targetRepo, false);
      }
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao salvar nota.', 'Failed to save note.'));
    } finally {
      setBusy(null);
    }
  }

  async function handlePlanMission(e: React.FormEvent) {
    e.preventDefault();
    if (!mTitle.trim() || !mRepo.trim() || !mObj.trim()) return;
    setBusy('plan');
    try {
      const created = await api.orchestratorMissionPlan({
        title: mTitle.trim(),
        repo_path: mRepo.trim(),
        objective: mObj.trim(),
      });
      setActiveMissionId(created.mission.id);
      setSub('map');
      setNewMissionOpen(false);
      setMTitle('');
      setMObj('');
      onToast(
        t(
          `Missão criada com ${tn(created.nodes.length, ['etapa conectada', 'etapas conectadas'], ['connected step', 'connected steps'])}.`,
          `Mission created with ${tn(created.nodes.length, ['etapa conectada', 'etapas conectadas'], ['connected step', 'connected steps'])}.`
        )
      );
      await loadAll();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao planejar missão.', 'Failed to plan mission.'));
    } finally {
      setBusy(null);
    }
  }

  async function handleLaunchPartitura(e: React.FormEvent) {
    e.preventDefault();
    if (!selectedTpl || !tplRepo.trim() || !tplGoal.trim()) return;
    setBusy('tpl');
    try {
      const created = await api.templateLaunch(selectedTpl.id, {
        repo_path: tplRepo.trim(),
        goal: tplGoal.trim(),
      });
      const locTpl = localizeBuiltinTemplate(selectedTpl, isEn);
      setActiveMissionId(created.mission.id);
      setSub('map');
      setPartiturasOpen(false);
      setSelectedTpl(null);
      setTplGoal('');
      onToast(
        t(
          `Missão "${locTpl.name}" aberta no mapa.`,
          `Mission "${locTpl.name}" opened on the map.`
        )
      );
      await loadAll();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao iniciar modelo.', 'Failed to launch template.'));
    } finally {
      setBusy(null);
    }
  }

  async function handleDispatchWave(id: string) {
    setBusy(`wave_${id}`);
    try {
      const r = await api.orchestratorMissionDispatch(id);
      onToast(
        r.dispatched.length > 0
          ? t(
              `${tn(r.dispatched.length, ['etapa iniciada', 'etapas iniciadas'], ['step started', 'steps started'])}.`,
              `${tn(r.dispatched.length, ['etapa iniciada', 'etapas iniciadas'], ['step started', 'steps started'])}.`
            )
          : t('Nenhuma etapa pronta para rodar agora.', 'No steps ready to run right now.')
      );
      await loadAll();
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao executar etapas prontas.', 'Failed to run ready steps.'));
    } finally {
      setBusy(null);
    }
  }

  // L25-01 + L26-01: Clear ALL collision-derived & manual form state atomically AND advance
  // `leaseModalGenRef` so any in-flight earlier acquisition response cannot close/wipe a newer draft!
  function resetLeaseModalState() {
    leaseModalGenRef.current += 1;
    setLRepo('');
    setLProvider('claude');
    setLFiles('');
    setLSelectedFiles([]);
    setLPreviewPaths([]);
    setLUnsupportedPaths([]);
    setLGitStatusUnavailable(false);
    setLCoordinationRecorded(false);
  }

  function closeLeaseModal() {
    setLeaseModal(false);
    resetLeaseModalState();
  }

  async function handleAcquireLease(e: React.FormEvent) {
    e.preventDefault();
    // M17-04 + M19-04 + M21-05: Deduplicate structured literal selections (`literal_files`) and
    // manual glob patterns (`files`) INDEPENDENTLY so identical text (e.g. literal `*.ts` + glob `*.ts`)
    // preserves both semantic channels without silently discarding the requested glob!
    const manualLines = lFiles
      .split(/\r?\n/)
      .map((s) => s.trim())
      .filter(Boolean);
    const literalFiles = Array.from(new Set(lSelectedFiles));
    const files = Array.from(new Set(manualLines));
    if (!lRepo.trim() || (literalFiles.length === 0 && files.length === 0)) return;
    const modalGen = leaseModalGenRef.current;
    const reqGen = ++leaseReqGenRef.current;
    setBusy('lease');
    try {
      const r = await api.orchestratorLeaseAcquire({
        repo_path: lRepo.trim(),
        files,
        literal_files: literalFiles,
        holder_provider: lProvider,
        ttl_mins: 30,
      });
      if (leaseModalGenRef.current === modalGen) {
        setLeaseModal(false);
        resetLeaseModalState();
      }
      const rejCount = r.rejected?.length ?? 0;
      const rejSuffix =
        rejCount > 0
          ? t(
              ` · ${tn(rejCount, ['caminho inválido ignorado', 'caminhos inválidos ignorados'], ['invalid path rejected', 'invalid paths rejected'])}.`,
              ` · ${tn(rejCount, ['caminho inválido ignorado', 'caminhos inválidos ignorados'], ['invalid path rejected', 'invalid paths rejected'])}.`
            )
          : '';
      onToast(
        (r.conflicts.length > 0
          ? t(
              `Conflito em ${r.conflicts[0].requested_file} (em uso por ${providerName(r.conflicts[0].held_by_provider, locale)}).`,
              `Conflict on ${r.conflicts[0].requested_file} (held by ${providerName(r.conflicts[0].held_by_provider, locale)}).`
            )
          : t(
              `${tn(r.acquired.length, ['arquivo reservado', 'arquivos reservados'], ['file locked', 'files locked'])} por 30 min.`,
              `${tn(r.acquired.length, ['arquivo reservado', 'arquivos reservados'], ['file locked', 'files locked'])} for 30 min.`
            )) + rejSuffix
      );
      await loadAll();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao reservar arquivo.', 'Failed to lock file.'));
    } finally {
      if (leaseReqGenRef.current === reqGen) {
        setBusy((cur) => (cur === 'lease' ? null : cur));
      }
    }
  }

  async function handleSendMsg(e: React.FormEvent) {
    e.preventDefault();
    if (!msgSubj.trim() || !msgBody.trim()) return;
    setBusy('msg');
    try {
      await api.orchestratorMessageSend({
        from_provider: msgFrom,
        to_provider: msgTo,
        project: activeMission?.mission.title || t('Geral', 'General'),
        subject: msgSubj.trim(),
        body: msgBody.trim(),
      });
      setMsgModal(false);
      setMsgSubj('');
      setMsgBody('');
      onToast(
        t(
          `Recado enviado para ${msgTo === 'all' ? 'todas as IAs' : providerName(msgTo, locale)}.`,
          `Message sent to ${msgTo === 'all' ? 'all AIs' : providerName(msgTo, locale)}.`
        )
      );
      await loadAll();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao enviar recado.', 'Failed to send message.'));
    } finally {
      setBusy(null);
    }
  }

  async function handleApplyWorkOrder(wo: WorkOrder) {
    if (woPendingById[wo.id]) return;
    const loaded = fullDiffByWoId[fullDiffKey(wo)];
    if (loaded?.hash_matches === false) {
        onToast(
          t(
            'O patch atual na cópia isolada diverge do SHA-256 verificado. Recarregue ou reenvie antes de aplicar.',
            'Current isolated copy patch differs from verified SHA-256. Refresh or recheck before applying.'
          )
        );
      return;
    }
    const _opId = ++woOpRef.current;
    void _opId;
    const targetId = wo.id;
    // R3-P1-06: Invalidate any in-flight `workOrderGet` read BEFORE & AFTER Apply so an older
    // read can never overwrite the newly applied status in `workOrders` or `pinnedSelectedWo`!
    woDetailSeqRef.current[targetId] = (woDetailSeqRef.current[targetId] ?? 0) + 1;
    setWoPendingById((prev) => ({ ...prev, [targetId]: 'apply' }));
    try {
      const updated = await api.workOrderApply(targetId);
      woDetailSeqRef.current[targetId] = (woDetailSeqRef.current[targetId] ?? 0) + 1;
      if (woInitialLoadRef.current?.id === targetId) {
        woInitialLoadRef.current = null;
      }
      setPinnedSelectedWo((cur) =>
        selectedWoIdRef.current === updated.id || cur?.id === updated.id ? updated : cur
      );
      setWorkOrders((prev) => prev.map((w) => (w.id === updated.id ? updated : w)));
      // H12-07: Never recommend destructive `git checkout -- .` which discards unrelated dirty work!
      onToast(
        t(
          'Mudanças aplicadas ao seu projeto. Revise com git diff ou reverta apenas este patch.',
          'Changes applied to your project. Review with git diff or reverse only this patch.'
        )
      );
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Falha ao aplicar mudanças.', 'Failed to apply changes.'));
    } finally {
      setWoPendingById((prev) => {
        if (!prev[targetId]) return prev;
        const next = { ...prev };
        delete next[targetId];
        return next;
      });
    }
  }

  async function handleSendWorkOrder(wo: WorkOrder, targetOverride?: 'claude' | 'codex' | 'gemini' | null) {
    if (woPendingById[wo.id]) return;
    const verdict = runVerdict(wo, locale, { topology, setup });
    const target = targetOverride ?? verdict.actionTargetId;
    if (!target) {
      onToast(
        verdict.sendDisabledReason ||
          t('Nenhuma IA disponível com cota livre para receber este envio.', 'No connected AI with available quota to receive this run.')
      );
      return;
    }
    const _opId = ++woOpRef.current;
    void _opId;
    const targetId = wo.id;
    const targetLabel = providerName(target, locale);
    // R3-P1-06: Invalidate any in-flight `workOrderGet` read BEFORE & AFTER Escalate!
    woDetailSeqRef.current[targetId] = (woDetailSeqRef.current[targetId] ?? 0) + 1;
    setWoPendingById((prev) => ({ ...prev, [targetId]: 'send' }));
    try {
      const updated = await api.workOrderEscalate(targetId, target);
      woDetailSeqRef.current[targetId] = (woDetailSeqRef.current[targetId] ?? 0) + 1;
      if (woInitialLoadRef.current?.id === targetId) {
        woInitialLoadRef.current = null;
      }
      setPinnedSelectedWo((cur) =>
        selectedWoIdRef.current === updated.id || cur?.id === updated.id ? updated : cur
      );
      setWorkOrders((prev) => prev.map((w) => (w.id === updated.id ? updated : w)));
      onToast(t(`Enviado para ${targetLabel}.`, `Sent to ${targetLabel}.`));
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Falha ao enviar execução.', 'Failed to send run.'));
    } finally {
      setWoPendingById((prev) => {
        if (!prev[targetId]) return prev;
        const next = { ...prev };
        delete next[targetId];
        return next;
      });
    }
  }

  // Compute spatial coordinates for DAG nodes so SVG bezier cables connect cleanly left -> right
  const dagLayout = useMemo(() => {
    if (!activeMission) return null;
    const nodes = activeMission.nodes;
    const idToIdx = new Map(nodes.map((n, i) => [n.id, i]));
    const depth = new Map<string, number>();
    const calcDepth = (n: MissionNode): number => {
      if (depth.has(n.id)) return depth.get(n.id)!;
      if (n.depends_on.length === 0) {
        depth.set(n.id, 0);
        return 0;
      }
      const d =
        1 +
        Math.max(
          ...n.depends_on.map((depId) => {
            const idx = idToIdx.get(depId);
            return idx !== undefined ? calcDepth(nodes[idx]) : 0;
          })
        );
      depth.set(n.id, d);
      return d;
    };
    nodes.forEach(calcDepth);

    const cols = new Map<number, MissionNode[]>();
    nodes.forEach((n) => {
      const col = depth.get(n.id) ?? 0;
      cols.set(col, [...(cols.get(col) ?? []), n]);
    });

    const nodeW = 216;
    const nodeH = 104;
    const colGap = 76;
    const rowGap = 24;
    const padX = 24;
    const padY = 26;

    const pos = new Map<string, { x: number; y: number }>();
    let maxW = 680;
    let maxH = 260;

    Array.from(cols.entries())
      .sort((a, b) => a[0] - b[0])
      .forEach(([col, list]) => {
        list.forEach((n, row) => {
          const x = padX + col * (nodeW + colGap);
          const y = padY + row * (nodeH + rowGap);
          pos.set(n.id, { x, y });
          maxW = Math.max(maxW, x + nodeW + padX);
          maxH = Math.max(maxH, y + nodeH + padY);
        });
      });

    const edges: Array<{ from: string; to: string; x1: number; y1: number; x2: number; y2: number; active: boolean; running: boolean }> = [];
    nodes.forEach((n) => {
      const target = pos.get(n.id);
      if (!target) return;
      n.depends_on.forEach((depId) => {
        const src = pos.get(depId);
        if (!src) return;
        edges.push({
          from: depId,
          to: n.id,
          x1: src.x + nodeW,
          y1: src.y + nodeH / 2,
          x2: target.x,
          y2: target.y + nodeH / 2,
          active: n.status === 'running' || n.status === 'ready',
          running: n.status === 'running',
        });
      });
    });

    return { nodes, pos, edges, width: maxW, height: maxH, nodeW, nodeH };
  }, [activeMission]);

  const statusSentence = useMemo(() => {
    if (!topology) return t('Sincronizando suas IAs…', 'Syncing your AIs…');
    const activeAis = topology.hub.active_ais;
    const left =
      activeAis > 0
        ? t(
            `${tn(activeAis, ['IA trabalhando', 'IAs trabalhando'], ['AI working', 'AIs working'])}`,
            `${tn(activeAis, ['IA trabalhando', 'IAs trabalhando'], ['AI working', 'AIs working'])}`
          )
        : t('IAs em espera', 'AIs idle');
    const g = topology.local_gpu;
    const right = g.active_economy?.running_shadow
      ? t('GPU local revisando', 'local GPU reviewing')
      : g.running_count > 0 || g.queued_count > 0
        ? t(
            `GPU local: ${g.running_count} rodando, ${g.queued_count} na fila`,
            `local GPU: ${g.running_count} running, ${g.queued_count} queued`
          )
        : g.arena_running
          ? t(`teste local ${g.arena_percent}%`, `local test ${g.arena_percent}%`)
          : t('GPU local livre', 'local GPU idle');
    return `${left} · ${right}`;
  }, [topology, t, tn]);

  const hasMissions = (orch?.missions.length ?? 0) > 0;

  return (
    <div>
      {/* Calm Header: Title, 1 sentence, 1 primary button */}
      <div className="st-page-head">
        <div>
          <h1 className="st-h1">{t('Fluxo', 'Flow')}</h1>
          <p className="st-sub">
            {t('Veja como suas IAs passam trabalho entre si.', 'See how your AIs pass work to each other.')}
          </p>
        </div>
        <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
          {onOpenMemory && (
            <button type="button" className="eq-btn ghost sm" onClick={onOpenMemory}>
              <Brain size={13} aria-hidden="true" /> {t('Notas', 'Notes')}
            </button>
          )}
          <button type="button" className="eq-btn soft sm" onClick={openDispatchComposer}>
            <Send size={13} aria-hidden="true" /> {t('Despachar sessão', 'Dispatch session')}
          </button>
          <button
            type="button"
            className="eq-btn primary sm"
            onClick={() => {
              setSelectedTpl(null);
              setPartiturasOpen(true);
            }}
          >
            <Plus size={13} aria-hidden="true" /> {t('Nova missão', 'New mission')}
          </button>
        </div>
      </div>

      {/* 3 Short Sub-tabs (zero counts so 390px never clips) */}
      <div style={{ marginBottom: 16 }}>
        <div className="eq-seg" role="tablist" aria-label={t('Seções de Fluxo', 'Flow sections')}>
          <button
            type="button"
            role="tab"
            aria-selected={sub === 'map'}
            className={`eq-seg-btn ${sub === 'map' ? 'active' : ''}`}
            onClick={() => setSub('map')}
          >
            {t('Mapa', 'Map')}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={sub === 'runs'}
            className={`eq-seg-btn ${sub === 'runs' ? 'active' : ''}`}
            onClick={() => setSub('runs')}
          >
            {t('Execuções', 'Runs')}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={sub === 'automations'}
            className={`eq-seg-btn ${sub === 'automations' ? 'active' : ''}`}
            onClick={() => setSub('automations')}
          >
            {t('Automações', 'Automations')}
          </button>
        </div>
      </div>

      {/* SUB 1: CALM SPATIAL MAP */}
      {sub === 'map' && (
        <div className="st-canvas-shell">
          <div className="st-canvas-toolbar">
            {hasMissions ? (
              <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                <button
                  type="button"
                  className={`eq-btn sm ${!activeMission ? 'primary' : 'soft'}`}
                  onClick={() => setActiveMissionId(null)}
                >
                  <Activity size={12} aria-hidden="true" /> {t('Ao vivo', 'Live')}
                </button>
                {orch!.missions.slice(0, 4).map((m) => (
                  <button
                    type="button"
                    key={m.mission.id}
                    className={`eq-btn sm ${activeMission?.mission.id === m.mission.id ? 'primary' : 'soft'}`}
                    onClick={() => setActiveMissionId(m.mission.id)}
                  >
                    {m.mission.title}
                  </button>
                ))}
              </div>
            ) : (
              <span
                style={{
                  fontSize: 12.5,
                  color: 'var(--eq-ink-2)',
                  display: 'inline-flex',
                  alignItems: 'center',
                  gap: 7,
                }}
              >
                <span
                  className={`eq-dot ${topology?.local_gpu.busy || (topology?.hub.active_ais ?? 0) > 0 ? 'green' : 'gray'}`}
                />
                <span>{statusSentence}</span>
              </span>
            )}

            {activeMission ? (
              <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                {confirmDeleteMissionId !== activeMission.mission.id && (
                  <button
                    type="button"
                    className="eq-btn primary sm"
                    disabled={busy === `wave_${activeMission.mission.id}`}
                    onClick={() => handleDispatchWave(activeMission.mission.id)}
                  >
                    <Play size={12} aria-hidden="true" /> {t('Executar etapas prontas', 'Run ready steps')}
                  </button>
                )}
                {confirmDeleteMissionId === activeMission.mission.id ? (
                  <div style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                    <button
                      type="button"
                      className="eq-btn danger sm"
                      disabled={deletingMissionId === activeMission.mission.id}
                      onClick={async () => {
                        const targetMissionId = activeMission.mission.id;
                        setDeletingMissionId(targetMissionId);
                        try {
                          await api.orchestratorMissionDelete(targetMissionId);
                          setConfirmDeleteMissionId((cur) => (cur === targetMissionId ? null : cur));
                          setActiveMissionId((cur) => (cur === targetMissionId ? null : cur));
                          onToast(t('Missão removida.', 'Mission deleted.'));
                          await loadAll(true);
                        } catch (err) {
                          onToast(
                            err instanceof Error
                              ? err.message
                              : t('Erro ao remover missão.', 'Failed to delete mission.')
                          );
                        } finally {
                          setDeletingMissionId((cur) => (cur === targetMissionId ? null : cur));
                        }
                      }}
                    >
                      {deletingMissionId === activeMission.mission.id
                        ? t('Removendo…', 'Deleting…')
                        : t('Confirmar', 'Delete')}
                    </button>
                    <button
                      ref={cancelDeleteBtnRef}
                      type="button"
                      className="eq-btn ghost sm"
                      disabled={deletingMissionId === activeMission.mission.id}
                      onClick={() => setConfirmDeleteMissionId(null)}
                    >
                      {t('Cancelar', 'Cancel')}
                    </button>
                  </div>
                ) : (
                  <button
                    type="button"
                    className="st-icon-btn"
                    title={t('Remover missão', 'Delete mission')}
                    aria-label={t('Remover missão', 'Delete mission')}
                    onClick={() => setConfirmDeleteMissionId(activeMission.mission.id)}
                  >
                    <Trash2 size={13} aria-hidden="true" />
                  </button>
                )}
              </div>
            ) : hasMissions ? (
              <span
                style={{
                  fontSize: 12,
                  color: 'var(--eq-ink-2)',
                  display: 'inline-flex',
                  alignItems: 'center',
                  gap: 6,
                }}
              >
                <span
                  className={`eq-dot ${topology?.local_gpu.busy || (topology?.hub.active_ais ?? 0) > 0 ? 'green' : 'gray'}`}
                />
                <span>{statusSentence}</span>
              </span>
            ) : null}
          </div>

          <div className="st-canvas-stage">
            {dagLayout ? (
              <div style={{ position: 'relative', width: dagLayout.width, height: dagLayout.height, margin: '0 auto' }}>
                <svg
                  width={dagLayout.width}
                  height={dagLayout.height}
                  style={{ position: 'absolute', inset: 0, pointerEvents: 'none' }}
                >
                  {dagLayout.edges.map((e) => {
                    const mx = (e.x1 + e.x2) / 2;
                    const d = `M ${e.x1} ${e.y1} C ${mx} ${e.y1}, ${mx} ${e.y2}, ${e.x2} ${e.y2}`;
                    return (
                      <g key={`${e.from}-${e.to}`}>
                        <path
                          d={d}
                          fill="none"
                          stroke={e.active ? 'var(--eq-blue)' : 'var(--eq-cable-muted)'}
                          strokeWidth={e.active ? 2 : 1.5}
                          strokeDasharray={e.running ? '6 5' : undefined}
                          className={e.running ? 'st-cable-animated' : ''}
                        />
                        <circle cx={e.x1} cy={e.y1} r={3.5} fill="var(--eq-ink-1)" />
                        <circle cx={e.x2} cy={e.y2} r={3.5} fill={e.active ? 'var(--eq-blue)' : 'var(--eq-ink-1)'} />
                      </g>
                    );
                  })}
                </svg>

                {dagLayout.nodes.map((node, idx) => {
                  const p = dagLayout.pos.get(node.id)!;
                  const em = ENGINE_META[node.assigned_engine] ?? {
                    label: providerName(node.assigned_engine, locale),
                    color: 'var(--eq-ink-3)',
                  };
                  return (
                    <div
                      key={node.id}
                      role="button"
                      tabIndex={0}
                      className={`st-node-card ${node.status}`}
                      style={{
                        position: 'absolute',
                        left: p.x,
                        top: p.y,
                        width: dagLayout.nodeW,
                        height: dagLayout.nodeH,
                        display: 'flex',
                        flexDirection: 'column',
                        justifyContent: 'space-between',
                      }}
                      onClick={() => setSelectedNode(node)}
                      onKeyDown={(e) => {
                        if (e.key === 'Enter' || e.key === ' ') {
                          e.preventDefault();
                          setSelectedNode(node);
                        }
                      }}
                    >
                      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
                        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 11.5, fontWeight: 600 }}>
                          <span style={{ width: 7, height: 7, borderRadius: '50%', background: em.color }} />
                          {providerName(node.assigned_engine, locale)}
                        </span>
                        <span
                          className={`eq-pill ${
                            node.status === 'done'
                              ? 'green'
                              : node.status === 'running'
                                ? 'blue'
                                : node.status === 'failed'
                                  ? 'red'
                                  : 'gray'
                          }`}
                          style={{ fontSize: 11, padding: '1px 7px' }}
                        >
                          {statusLabel(node.status, isEn)}
                        </span>
                      </div>
                      <div
                        style={{
                          fontSize: 13,
                          fontWeight: 600,
                          lineHeight: 1.25,
                          overflow: 'hidden',
                          textOverflow: 'ellipsis',
                          whiteSpace: 'nowrap',
                        }}
                      >
                        {idx + 1}. {node.title}
                      </div>
                      <div
                        style={{
                          fontSize: 11.5,
                          color: 'var(--eq-ink-3)',
                          overflow: 'hidden',
                          textOverflow: 'ellipsis',
                          whiteSpace: 'nowrap',
                        }}
                      >
                        {node.spec}
                      </div>
                    </div>
                  );
                })}
              </div>
            ) : (
              (() => {
                const fallbackProviders: TopologyProviderNode[] = [
                  {
                    provider: 'claude',
                    label: 'Claude',
                    state: 'idle',
                    active_count: 0,
                    attention_count: 0,
                    current_project: null,
                    current_activity_pt: t('Em espera', 'Idle'),
                    meta_pt: t('Sincronizando…', 'Syncing…'),
                    owns_local_job: false,
                    sessions: [],
                  },
                  {
                    provider: 'codex',
                    label: 'Codex',
                    state: 'idle',
                    active_count: 0,
                    attention_count: 0,
                    current_project: null,
                    current_activity_pt: t('Em espera', 'Idle'),
                    meta_pt: t('Sincronizando…', 'Syncing…'),
                    owns_local_job: false,
                    sessions: [],
                  },
                  {
                    provider: 'gemini',
                    label: 'Antigravity',
                    state: 'idle',
                    active_count: 0,
                    attention_count: 0,
                    current_project: null,
                    current_activity_pt: t('Em espera', 'Idle'),
                    meta_pt: t('Sincronizando…', 'Syncing…'),
                    owns_local_job: false,
                    sessions: [],
                  },
                ];
                const provNodes = topology?.providers?.length ? topology.providers : fallbackProviders;
                const hub = topology?.hub;
                const gpu = topology?.local_gpu;
                const gpuBusy = Boolean(gpu?.busy || gpu?.arena_running);
                const gpuRun0 = gpu?.running_jobs?.[0] ?? null;
                const gpuLast = gpu?.recent_jobs?.[0] ?? null;

                // Calm 344px stage layout (Blueprint §4.2)
                const leftTops = [24, 128, 232]; // node height 88
                const leftCenterYs = [68, 172, 276];
                const hubCenterY = 172; // hub: top 120, height 104
                const gpuCenterY = 92; // GPU: top 40, height 104
                const notesCenterY = 256; // notes: top 204, height 104

                const translateNodeActivity = (raw: string | null | undefined, fallbackEn: string) => {
                  if (!raw) return isEn ? fallbackEn : '';
                  if (!isEn) return raw;
                  const normalized = raw
                    .replace(/Livre · pronto p\/ arquitetura & revisão/gi, 'Idle · ready for architecture & review')
                    .replace(/Livre · pronto p\/ edições pesadas/gi, 'Idle · ready for heavy edits')
                    .replace(/Livre · pronto p\/ pesquisa & visual/gi, 'Idle · ready for research & visual')
                    .replace(/ativo agora · clique para inspecionar\.?/gi, 'Active now')
                    .replace(/\bAtivo agora\b/gi, 'Active now')
                    .replace(/Sem sessões ativas/gi, 'No active sessions')
                    .replace(/Sem sessão ativa/gi, 'No active session');
                  return localizeProviderText(normalized, locale);
                };

                // Hub non-zero facts only (Blueprint §4.2)
                const hubFacts: string[] = [];
                if (hub) {
                  if (hub.pending_handoffs > 0) {
                    hubFacts.push(
                      tn(
                        hub.pending_handoffs,
                        ['bastão pendente', 'bastões pendentes'],
                        ['handoff waiting', 'handoffs waiting']
                      )
                    );
                  }
                  if (hub.unread_messages > 0) {
                    hubFacts.push(
                      tn(
                        hub.unread_messages,
                        ['recado não lido', 'recados não lidos'],
                        ['unread note', 'unread notes']
                      )
                    );
                  }
                  if (hub.leases_count > 0) {
                    hubFacts.push(
                      tn(
                        hub.leases_count,
                        ['arquivo reservado', 'arquivos reservados'],
                        ['locked file', 'locked files']
                      )
                    );
                  }
                }
                const hubLine =
                  hubFacts.length > 0
                    ? hubFacts.slice(0, 2).join(' · ')
                    : t('Tudo em sincronia', 'All in sync');

                // Local GPU single status line
                const gpuPillTone =
                  gpu && (gpu.running_count > 0 || gpu.queued_count > 0 || gpu.active_economy?.running_shadow)
                    ? 'blue'
                    : gpu?.arena_running
                      ? 'amber'
                      : 'green';
                const gpuPillLabel = gpu?.arena_running
                  ? t(`Teste ${gpu.arena_percent}%`, `Test ${gpu.arena_percent}%`)
                  : gpu && (gpu.running_count > 0 || gpu.queued_count > 0)
                    ? t(`${gpu.running_count} rodando`, `${gpu.running_count} running`)
                    : gpu?.active_economy?.running_shadow
                      ? t('Revisando', 'Reviewing')
                      : t('Livre', 'Idle');
                const gpuSummaryLine = gpuRun0
                  ? gpuRun0.title
                  : gpu?.active_economy?.running_shadow
                    ? localizeGpuAction(gpu.active_economy.current_action_pt, locale)
                    : gpu?.arena_running
                      ? gpu.arena_status_pt || t('Benchmark local em andamento…', 'Local benchmark running…')
                      : gpuLast
                        ? t(`Última: ${gpuLast.title}`, `Last: ${gpuLast.title}`)
                        : t('Pronta para pequenas tarefas ($0)', 'Ready for small jobs ($0)');

                // Notes single fact line (no instructional copy)
                const notesFactLine = hub
                  ? [
                      hub.memories_count > 0
                        ? tn(
                            hub.memories_count,
                            ['memória compartilhada', 'memórias compartilhadas'],
                            ['shared memory', 'shared memories']
                          )
                        : null,
                      hub.leases_count > 0
                        ? tn(
                            hub.leases_count,
                            ['arquivo protegido', 'arquivos protegidos'],
                            ['protected file', 'protected files']
                          )
                        : null,
                    ]
                      .filter(Boolean)
                      .join(' · ') || t('Contexto vivo em disco', 'Live context on disk')
                  : t('Contexto vivo em disco', 'Live context on disk');

                return (
                  <>
                    {/* MOBILE-FIRST VERTICAL TOPOLOGY (plain dashed connectors, zero text labels) */}
                    <div className="st-topo-mobile">
                      <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
                        {provNodes.slice(0, 3).map((pn) => {
                          const pillClass = pn.state === 'working' ? 'blue' : pn.state === 'attention' ? 'amber' : 'gray';
                          const pillText =
                            pn.state === 'working'
                              ? pn.active_count > 1
                                ? t(`${pn.active_count} ativas`, `${pn.active_count} active`)
                                : t('Trabalhando', 'Working')
                              : pn.state === 'attention'
                                ? t('Atenção', 'Attention')
                                : t('Livre', 'Idle');
                          // Claude L19-02: Route mobile topology through the centralized NaN-safe quota resolver!
                          const qSnap = resolveProviderQuotaSnapshot(
                            pn.provider as 'claude' | 'codex' | 'gemini',
                            null,
                            topology
                          );
                          const pct = qSnap.usedPct ?? 0;
                          const isEst = qSnap.isEstimate;
                          const isOut = isProviderQuotaExhausted(qSnap);
                          const phaseCls = isEst || qSnap.usedPct === null ? '' : isOut ? 'out' : pct >= 80 ? 'low' : '';
                          const mobPillClass = isOut && pn.state === 'idle' ? 'red' : pillClass;
                          const mobPillText = isOut && pn.state === 'idle' ? t('No limite', 'At limit') : pillText;
                          return (
                            <div
                              key={`mob-${pn.provider}`}
                              role="button"
                              tabIndex={0}
                              className="st-node-card"
                              style={{ padding: '10px 12px', display: 'flex', flexDirection: 'column', gap: 4 }}
                              onClick={() => setInspectedProvider(pn.provider)}
                              onKeyDown={(e) => {
                                if (e.key === 'Enter' || e.key === ' ') {
                                  e.preventDefault();
                                  setInspectedProvider(pn.provider);
                                }
                              }}
                            >
                              <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8 }}>
                                <span style={{ display: 'inline-flex', alignItems: 'center', gap: 7, fontWeight: 600, fontSize: 13 }}>
                                  <span
                                    className={`eq-phase ${phaseCls}`}
                                    style={{ ['--p' as string]: pct }}
                                    aria-hidden="true"
                                  />
                                  {providerName(pn.provider, locale)}
                                  {pct >= 80 && !isEst && (
                                    <span style={{ fontSize: 11, fontWeight: 500, color: isOut ? 'var(--eq-fail)' : 'var(--eq-ink-3)' }}>
                                      {pct}%
                                    </span>
                                  )}
                                </span>
                                <span className={`eq-pill ${mobPillClass}`} style={{ fontSize: 11 }}>
                                  {mobPillText}
                                </span>
                              </div>
                              <div
                                style={{
                                  fontSize: 12,
                                  color: 'var(--eq-ink-2)',
                                  overflow: 'hidden',
                                  textOverflow: 'ellipsis',
                                  whiteSpace: 'nowrap',
                                }}
                              >
                                {pn.current_project
                                  ? pn.current_project === 'Sessões gerais'
                                    ? t('Sessões gerais', 'General sessions')
                                    : pn.current_project
                                  : isOut
                                    ? t(
                                        `Cota semanal esgotada${qSnap.resetCountdown ? ` · renova em ${qSnap.resetCountdown}` : ''}`,
                                        `Weekly limit reached${qSnap.resetCountdown ? ` · resets in ${qSnap.resetCountdown}` : ''}`
                                      )
                                    : translateNodeActivity(pn.meta_pt, 'Synced')}
                              </div>
                            </div>
                          );
                        })}
                      </div>

                      <div
                        className="st-topo-mob-connector"
                        aria-hidden="true"
                        style={{
                          height: 18,
                          width: 0,
                          margin: '2px auto',
                          padding: 0,
                          borderLeft: '1.5px dashed var(--eq-line-strong)',
                        }}
                      />

                      <div
                        role="button"
                        tabIndex={0}
                        className="st-node-card st-hub-node"
                        style={{
                          padding: '12px 14px',
                          display: 'flex',
                          justifyContent: 'space-between',
                          alignItems: 'center',
                          gap: 10,
                        }}
                        onClick={() => setHubDrawerOpen(true)}
                        onKeyDown={(e) => {
                          if (e.key === 'Enter' || e.key === ' ') {
                            e.preventDefault();
                            setHubDrawerOpen(true);
                          }
                        }}
                      >
                        <div>
                          <div style={{ fontSize: 13.5, fontWeight: 600 }}>Equinox Hub</div>
                          <div className="st-hub-sub" style={{ fontSize: 11.5 }}>{hubLine}</div>
                        </div>
                        {hub && hub.tokens_saved_total > 0 && (
                          <span style={{ fontSize: 11, fontWeight: 600, opacity: 0.9 }}>
                            ~{fmtTokens(hub.tokens_saved_total)}
                          </span>
                        )}
                      </div>

                      <div
                        className="st-topo-mob-connector"
                        aria-hidden="true"
                        style={{
                          height: 18,
                          width: 0,
                          margin: '2px auto',
                          padding: 0,
                          borderLeft: '1.5px dashed var(--eq-line-strong)',
                        }}
                      />

                      <div className="eq-grid-2-resp" style={{ gap: 8 }}>
                        <div
                          role="button"
                          tabIndex={0}
                          className="st-node-card"
                          style={{ padding: '10px 12px', minWidth: 0 }}
                          onClick={() => setGpuInspectorOpen(true)}
                          onKeyDown={(e) => {
                            if (e.key === 'Enter' || e.key === ' ') {
                              e.preventDefault();
                              setGpuInspectorOpen(true);
                            }
                          }}
                        >
                          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 6 }}>
                            <span style={{ fontWeight: 600, fontSize: 12.5, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                              {t('GPU Local', 'Local GPU')}
                            </span>
                            <span className={`eq-pill ${gpuPillTone}`} style={{ fontSize: 11, padding: '1px 6px', flexShrink: 0 }}>
                              {gpuPillLabel}
                            </span>
                          </div>
                          <div
                            style={{
                              fontSize: 11.5,
                              color: 'var(--eq-ink-2)',
                              marginTop: 6,
                              overflow: 'hidden',
                              textOverflow: 'ellipsis',
                              whiteSpace: 'nowrap',
                            }}
                          >
                            {gpuSummaryLine}
                          </div>
                        </div>
                        <div
                          role="button"
                          tabIndex={0}
                          className="st-node-card"
                          style={{ padding: '10px 12px', minWidth: 0 }}
                          onClick={openNotesDrawer}
                          onKeyDown={(e) => {
                            if (e.key === 'Enter' || e.key === ' ') {
                              e.preventDefault();
                              openNotesDrawer();
                            }
                          }}
                        >
                          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 6 }}>
                            <span style={{ fontWeight: 600, fontSize: 12.5, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                              {t('Notas', 'Notes')}
                            </span>
                            <span className="eq-pill gray" style={{ fontSize: 11, padding: '1px 6px', flexShrink: 0 }}>
                              {hub?.notes_count ?? 0} .md
                            </span>
                          </div>
                          <div
                            style={{
                              fontSize: 11.5,
                              color: 'var(--eq-ink-2)',
                              marginTop: 6,
                              overflow: 'hidden',
                              textOverflow: 'ellipsis',
                              whiteSpace: 'nowrap',
                            }}
                          >
                            {notesFactLine}
                          </div>
                        </div>
                      </div>
                    </div>

                    {/* DESKTOP LIVE WIRED TOPOLOGY (344px calm stage, 88px AI cards, inverted Hub) */}
                    <div className="st-topo-desktop" style={{ position: 'relative', width: 868, height: 344, margin: '0 auto' }}>
                      <svg
                        className="st-topo-cables-desktop"
                        width={868}
                        height={344}
                        style={{ position: 'absolute', inset: 0, pointerEvents: 'none' }}
                      >
                        {/* Cables: Frontier Providers -> Equinox Hub */}
                        {provNodes.slice(0, 3).map((pn, i) => {
                          const y1 = leftCenterYs[i] ?? 172;
                          const d = `M 262 ${y1} C 300 ${y1}, 300 ${hubCenterY}, 338 ${hubCenterY}`;
                          const active = pn.state === 'working' || pn.state === 'attention' || pn.owns_local_job;
                          const stroke = pn.owns_local_job
                            ? 'var(--eq-green)'
                            : pn.state === 'attention'
                              ? 'var(--eq-amber)'
                              : pn.state === 'working'
                                ? 'var(--eq-blue)'
                                : 'var(--eq-cable-muted)';
                          return (
                            <g key={pn.provider}>
                              <path
                                d={d}
                                fill="none"
                                stroke={stroke}
                                strokeWidth={active ? 2 : 1.4}
                                strokeDasharray="6 5"
                                className={active ? 'st-cable-animated' : ''}
                              />
                              <circle cx={262} cy={y1} r={3.5} fill={active ? stroke : 'var(--eq-ink-4)'} />
                            </g>
                          );
                        })}

                        {/* Cable: Equinox Hub -> Local GPU */}
                        <path
                          d={`M 514 ${hubCenterY} C 550 ${hubCenterY}, 550 ${gpuCenterY}, 584 ${gpuCenterY}`}
                          fill="none"
                          stroke={gpuBusy ? 'var(--eq-green)' : 'var(--eq-cable-muted)'}
                          strokeWidth={gpuBusy ? 2.2 : 1.5}
                          strokeDasharray="6 5"
                          className={gpuBusy ? 'st-cable-animated' : ''}
                        />
                        <circle cx={584} cy={gpuCenterY} r={3.5} fill={gpuBusy ? 'var(--eq-green)' : 'var(--eq-ink-4)'} />

                        {/* Cable: Equinox Hub -> Notes & Memory (calm static state: leases are held locks, not active transfers) */}
                        <path
                          d={`M 514 ${hubCenterY} C 550 ${hubCenterY}, 550 ${notesCenterY}, 584 ${notesCenterY}`}
                          fill="none"
                          stroke={(hub?.leases_count ?? 0) > 0 ? 'var(--eq-blue)' : 'var(--eq-cable-muted)'}
                          strokeWidth={(hub?.leases_count ?? 0) > 0 ? 1.8 : 1.4}
                          strokeDasharray={(hub?.leases_count ?? 0) > 0 ? undefined : '6 5'}
                        />
                        <circle cx={584} cy={notesCenterY} r={3.5} fill="var(--eq-ink-3)" />
                        <circle cx={338} cy={hubCenterY} r={3.5} fill="var(--eq-ink-1)" />
                        <circle cx={514} cy={hubCenterY} r={3.5} fill="var(--eq-ink-1)" />
                      </svg>

                      {/* LEFT COLUMN: 88px AI Nodes with Phase Disc */}
                      {provNodes.slice(0, 3).map((pn, i) => {
                        const cardStateClass =
                          pn.state === 'working' ? 'running' : pn.state === 'attention' ? 'failed' : '';
                        const pillClass =
                          pn.state === 'working' ? 'blue' : pn.state === 'attention' ? 'amber' : 'gray';
                        const pillText =
                          pn.state === 'working'
                            ? pn.active_count > 1
                              ? t(`${pn.active_count} ativas`, `${pn.active_count} active`)
                              : t('Trabalhando', 'Working')
                            : pn.state === 'attention'
                              ? t('Atenção', 'Attention')
                              : t('Livre', 'Idle');
                        // M17-03: Centralized finite-pct + bound-provenance resolver (never coerces null -> 0!)
                        const provId =
                          pn.provider === 'claude' || pn.provider === 'codex' || pn.provider === 'gemini'
                            ? pn.provider
                            : null;
                        const qSnap = provId ? resolveProviderQuotaSnapshot(provId, null, topology) : null;
                        const pct = qSnap?.usedPct ?? 0;
                        const isEst = qSnap ? qSnap.isEstimate : true;
                        const isOut = isProviderQuotaExhausted(qSnap);
                        const phaseCls =
                          isEst || qSnap?.usedPct == null ? '' : isOut ? 'out' : pct >= 80 ? 'low' : '';
                        const deskPillClass = isOut && pn.state === 'idle' ? 'red' : pillClass;
                        const deskPillText = isOut && pn.state === 'idle' ? t('No limite', 'At limit') : pillText;
                        const aiDisplay = providerName(pn.provider, locale);
                        const srcWord = qSnap
                          ? locale === 'en'
                            ? qSnap.sourceWordEn
                            : qSnap.sourceWordPt
                          : t('estimativa', 'estimate');
                        const phaseTip =
                          qSnap?.usedPct != null
                            ? t(
                                `${aiDisplay}: ${pct}% da semana usado (${srcWord})${qSnap.resetCountdown ? `, renova em ${qSnap.resetCountdown}` : ''}`,
                                `${aiDisplay}: ${pct}% of this week used (${srcWord})${qSnap.resetCountdown ? `, resets in ${qSnap.resetCountdown}` : ''}`
                              )
                            : aiDisplay;

                        return (
                          <div
                            key={pn.provider}
                            role="button"
                            tabIndex={0}
                            className={`st-node-card ${cardStateClass}`}
                            style={{
                              position: 'absolute',
                              left: 14,
                              top: leftTops[i],
                              width: 248,
                              height: 88,
                              padding: '10px 13px',
                              display: 'flex',
                              flexDirection: 'column',
                              justifyContent: 'space-between',
                              borderColor:
                                pn.state === 'attention'
                                  ? 'var(--eq-need-line)'
                                  : isOut
                                    ? 'var(--eq-fail-line)'
                                    : pn.owns_local_job
                                      ? 'var(--eq-ok-line)'
                                      : undefined,
                            }}
                            onClick={() => setInspectedProvider(pn.provider)}
                            onKeyDown={(e) => {
                              if (e.key === 'Enter' || e.key === ' ') {
                                e.preventDefault();
                                setInspectedProvider(pn.provider);
                              }
                            }}
                            title={phaseTip}
                          >
                            <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
                              <span style={{ display: 'inline-flex', alignItems: 'center', gap: 7, fontWeight: 600, fontSize: 13 }}>
                                <span
                                  className={`eq-phase ${phaseCls}`}
                                  style={{ ['--p' as string]: pct }}
                                  aria-hidden="true"
                                />
                                {aiDisplay}
                                {!isEst && pct >= 80 && (
                                  <span style={{ fontSize: 11, fontWeight: 500, color: isOut ? 'var(--eq-fail)' : 'var(--eq-ink-3)' }}>
                                    {pct}%
                                  </span>
                                )}
                              </span>
                              <span className={`eq-pill ${deskPillClass}`} style={{ fontSize: 11, padding: '1px 7px' }}>
                                {deskPillText}
                              </span>
                            </div>

                            <div style={{ minWidth: 0 }}>
                              <div
                                style={{
                                  fontSize: 12.5,
                                  fontWeight: pn.current_project ? 600 : 500,
                                  color: pn.current_project ? 'var(--eq-ink-1)' : 'var(--eq-ink-2)',
                                  overflow: 'hidden',
                                  textOverflow: 'ellipsis',
                                  whiteSpace: 'nowrap',
                                }}
                              >
                                {pn.current_project
                                  ? pn.current_project === 'Sessões gerais'
                                    ? t('Sessões gerais', 'General sessions')
                                    : pn.current_project
                                  : translateNodeActivity(pn.meta_pt, 'No active session')}
                              </div>
                              <div
                                style={{
                                  fontSize: 11.5,
                                  color: isOut && pn.state === 'idle' ? 'var(--eq-fail)' : 'var(--eq-ink-3)',
                                  overflow: 'hidden',
                                  textOverflow: 'ellipsis',
                                  whiteSpace: 'nowrap',
                                  marginTop: 1,
                                }}
                              >
                                {isOut && pn.state === 'idle'
                                  ? t(
                                      `Cota semanal esgotada${qSnap?.resetCountdown ? ` · renova em ${qSnap.resetCountdown}` : ''}`,
                                      `Weekly limit reached${qSnap?.resetCountdown ? ` · resets in ${qSnap.resetCountdown}` : ''}`
                                    )
                                  : translateNodeActivity(pn.current_activity_pt, 'Ready')}
                              </div>
                            </div>
                          </div>
                        );
                      })}

                      {/* CENTER COLUMN: Theme-aware Equinox Hub (opens "Shared between your AIs" drawer) */}
                      <div
                        role="button"
                        tabIndex={0}
                        className="st-node-card st-hub-node"
                        style={{
                          position: 'absolute',
                          left: 338,
                          top: 120,
                          width: 176,
                          height: 104,
                          padding: '13px 14px',
                          display: 'flex',
                          flexDirection: 'column',
                          justifyContent: 'space-between',
                        }}
                        onClick={() => setHubDrawerOpen(true)}
                        onKeyDown={(e) => {
                          if (e.key === 'Enter' || e.key === ' ') {
                            e.preventDefault();
                            setHubDrawerOpen(true);
                          }
                        }}
                        title={t('Abrir compartilhado entre suas IAs', 'Open shared between your AIs')}
                      >
                        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
                          <span style={{ fontSize: 13.5, fontWeight: 600 }}>Equinox Hub</span>
                          <span className={`eq-dot ${gpuBusy || (hub?.active_ais ?? 0) > 0 ? 'green' : 'gray'}`} />
                        </div>
                        <div
                          className="st-hub-sub"
                          style={{
                            fontSize: 11.5,
                            lineHeight: 1.35,
                            fontVariantNumeric: 'tabular-nums',
                          }}
                        >
                          {hubLine}
                        </div>
                        {hub && hub.tokens_saved_total > 0 ? (
                          <div style={{ fontSize: 11, fontWeight: 600, opacity: 0.92, fontVariantNumeric: 'tabular-nums' }}>
                            {t(`~${fmtTokens(hub.tokens_saved_total)} poupados`, `~${fmtTokens(hub.tokens_saved_total)} saved`)}
                          </div>
                        ) : (
                          <div className="st-hub-sub" style={{ fontSize: 11 }}>{t('Travas & recados', 'Locks & notes')}</div>
                        )}
                      </div>

                      {/* RIGHT TOP: Calm 104px Local GPU Node */}
                      <div
                        role="button"
                        tabIndex={0}
                        className={`st-node-card ${gpuBusy ? 'running' : 'done'}`}
                        style={{
                          position: 'absolute',
                          left: 584,
                          top: 40,
                          width: 270,
                          height: 104,
                          padding: '12px 14px',
                          display: 'flex',
                          flexDirection: 'column',
                          justifyContent: 'space-between',
                          borderColor: gpuBusy ? 'var(--eq-green)' : undefined,
                        }}
                        onClick={() => setGpuInspectorOpen(true)}
                        onKeyDown={(e) => {
                          if (e.key === 'Enter' || e.key === ' ') {
                            e.preventDefault();
                            setGpuInspectorOpen(true);
                          }
                        }}
                        title={t('Inspecionar GPU local e fila', 'Inspect local GPU and queue')}
                      >
                        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
                          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 7, fontWeight: 600, fontSize: 13 }}>
                            <span
                              className={`eq-dot ${gpuBusy ? 'green' : gpu?.engine_status === 'offline' ? 'gray' : 'green'}`}
                            />
                            {t('GPU Local', 'Local GPU')}
                            {gpu?.dual_lane_active && (
                              <span className="eq-pill blue" style={{ fontSize: 10, padding: '0px 5px' }}>
                                Dual
                              </span>
                            )}
                          </span>
                          <span className={`eq-pill ${gpuPillTone}`} style={{ fontSize: 11, padding: '1px 7px' }}>
                            {gpuPillLabel}
                          </span>
                        </div>
                        <div
                          style={{
                            fontSize: 12.5,
                            color: 'var(--eq-ink-2)',
                            overflow: 'hidden',
                            textOverflow: 'ellipsis',
                            whiteSpace: 'nowrap',
                          }}
                        >
                          {gpuSummaryLine}
                        </div>
                      </div>

                      {/* RIGHT BOTTOM: Calm 104px Notes & Memory Node (no instructional line) */}
                      <div
                        role="button"
                        tabIndex={0}
                        className="st-node-card"
                        style={{
                          position: 'absolute',
                          left: 584,
                          top: 204,
                          width: 270,
                          height: 104,
                          padding: '12px 14px',
                          display: 'flex',
                          flexDirection: 'column',
                          justifyContent: 'space-between',
                        }}
                        onClick={openNotesDrawer}
                        onKeyDown={(e) => {
                          if (e.key === 'Enter' || e.key === ' ') {
                            e.preventDefault();
                            openNotesDrawer();
                          }
                        }}
                      >
                        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
                          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontWeight: 600, fontSize: 13 }}>
                            <FileText size={13} aria-hidden="true" /> {t('Notas e memória', 'Notes & memory')}
                          </span>
                          <span className="eq-pill gray" style={{ fontSize: 11, padding: '1px 7px' }}>
                            {hub?.notes_count ?? 0} .md
                          </span>
                        </div>
                        <div
                          style={{
                            fontSize: 12.5,
                            color: 'var(--eq-ink-2)',
                            overflow: 'hidden',
                            textOverflow: 'ellipsis',
                            whiteSpace: 'nowrap',
                          }}
                        >
                          {notesFactLine}
                        </div>
                      </div>
                    </div>
                  </>
                );
              })()
            )}
          </div>
        </div>
      )}

      {/* SUB 2: RUNS LIST (Always-visible search strip + compact collapsed Active Economy bar so Runs appear above the fold!) */}
      {sub === 'runs' && (
        <div className="st-panel">
          <div
            style={{
              padding: '10px 16px',
              borderBottom: '1px solid var(--eq-line, rgba(128,128,128,0.16))',
              display: 'flex',
              alignItems: 'center',
              gap: 8,
              flexWrap: 'wrap',
              fontSize: 12,
              background: 'var(--eq-canvas)',
            }}
          >
            {runsDiag && runsDiag.total > 0 ? (
              <>
                <span style={{ fontWeight: 600, color: 'var(--eq-ink-1)', fontVariantNumeric: 'tabular-nums' }}>
                  {t(
                    `Últimas ${runsDiag.total}: ${runsDiag.success_rate_pct.toFixed(0)}% OK`,
                    `Last ${runsDiag.total}: ${runsDiag.success_rate_pct.toFixed(0)}% pass`
                  )}
                </span>
                {runsDiag.failure_buckets.length > 0 && (
                  <>
                    <span style={{ color: 'var(--eq-ink-3)' }}>·</span>
                    {runsDiag.failure_buckets.slice(0, 4).map((b) => {
                      const active = runBucketFilter === b.bucket;
                      return (
                        <button
                          key={b.bucket}
                          type="button"
                          className={`eq-pill ${active ? 'red' : 'amber'}`}
                          style={{
                            fontSize: 11,
                            fontVariantNumeric: 'tabular-nums',
                            cursor: 'pointer',
                            border: active ? '1px solid currentColor' : '1px solid transparent',
                          }}
                          aria-pressed={active}
                          onClick={() => setRunBucketFilter(active ? null : b.bucket)}
                        >
                          {isEn ? b.label_en : b.label_pt} ({b.count})
                        </button>
                      );
                    })}
                  </>
                )}
              </>
            ) : (
              <span style={{ fontWeight: 600, color: 'var(--eq-ink-2)' }}>
                {runsStatus === 'loading'
                  ? t('Carregando execuções…', 'Loading runs…')
                  : t('Execuções recentes', 'Recent runs')}
              </span>
            )}
            {(runBucketFilter || runSearch.trim()) && (
              <button
                type="button"
                className="eq-btn ghost sm"
                style={{ fontSize: 11, padding: '2px 8px' }}
                onClick={() => {
                  setRunBucketFilter(null);
                  setRunSearch('');
                }}
              >
                {t('Limpar filtro', 'Clear filter')}
              </button>
            )}
            <input
              type="search"
              className="eq-input"
              value={runSearch}
              onChange={(e) => setRunSearch(e.target.value)}
              placeholder={t('Filtrar execuções…', 'Filter runs…')}
              aria-label={t('Filtrar execuções', 'Filter runs')}
              style={{
                marginLeft: 'auto',
                maxWidth: 190,
                height: 28,
                fontSize: 12,
                padding: '2px 10px',
              }}
            />
          </div>
          {activeEcon && (
            <div style={{ padding: '8px 16px', borderBottom: '1px solid var(--eq-line, rgba(128,128,128,0.16))' }}>
              <div style={{ display: 'flex', alignItems: 'flex-start', gap: 10, justifyContent: 'space-between' }}>
                <details className="eq-more" style={{ flex: 1, minWidth: 0, border: 'none', background: 'transparent' }}>
                  <summary style={{ padding: '4px 0', fontSize: 12.5, display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                    <span style={{ display: 'inline-flex', alignItems: 'center', gap: 7, flexWrap: 'wrap' }}>
                      <span style={{ fontWeight: 600 }}>
                        {t('GPU local em segundo plano', 'Background local GPU')}
                      </span>
                      {activeEcon.recruitment_status === 'working' && (
                        <span className="eq-pill green" style={{ fontSize: 10.5 }} title={t(activeEcon.recruitment_note_pt || '', activeEcon.recruitment_note_en || '')}>
                          {t('GPU ativa', 'GPU working')}
                        </span>
                      )}
                      {activeEcon.recruitment_status === 'underutilized' && (
                        <span className="eq-pill amber" style={{ fontSize: 10.5 }} title={t(activeEcon.recruitment_note_pt || '', activeEcon.recruitment_note_en || '')}>
                          {t(`GPU ociosa ${activeEcon.gpu_idle_mins}m`, `GPU idle ${activeEcon.gpu_idle_mins}m`)}
                        </span>
                      )}
                      {activeEcon.recruitment_status === 'recruiting' && (
                        <span className="eq-pill blue" style={{ fontSize: 10.5 }} title={t(activeEcon.recruitment_note_pt || '', activeEcon.recruitment_note_en || '')}>
                          {t('Recrutando', 'Recruiting')}
                        </span>
                      )}
                      <span style={{ fontWeight: 400, color: 'var(--eq-ink-3)', fontVariantNumeric: 'tabular-nums' }}>
                        · {tn(activeEcon.total_offers_sent, ['oferta', 'ofertas'], ['offer', 'offers'])} ·{' '}
                        {tn(activeEcon.total_shadow_runs, ['revisão auto', 'revisões auto'], ['auto review', 'auto reviews'])} · ~{fmtTokens(activeEcon.total_tokens_saved)}{' '}
                        {t('poupados', 'saved')}
                      </span>
                    </span>
                  </summary>
                  <div className="eq-more-body" style={{ display: 'flex', flexDirection: 'column', gap: 10, padding: '8px 0 4px' }}>
                    {activeEcon.active_offers.length > 0 && (
                      <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
                        <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                          {activeEcon.active_offers.map((o) => (
                            <span key={o.provider} className="eq-pill gray" style={{ fontSize: 11 }}>
                              {o.provider_label} · {o.project} · {o.level_code} ·{' '}
                              {t('aguardando IA aceitar', 'waiting for AI')}
                            </span>
                          ))}
                        </div>
                        <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                          {t(
                            'Ofertas são enviadas via hook/inbox e só viram uma execução abaixo quando a IA delega uma edição via equinox_offload_task.',
                            'Offers are delivered via hook/inbox and appear in Runs below once the AI delegates an edit via equinox_offload_task.'
                          )}
                        </div>
                      </div>
                    )}
                    {activeEcon.recent_shadows.length > 0 && (
                      <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
                        {activeEcon.recent_shadows.slice(0, 6).map((sh) => (
                          <div
                            key={sh.id}
                            style={{
                              padding: '7px 10px',
                              borderRadius: 6,
                              background: 'var(--eq-canvas)',
                              border: '1px solid var(--eq-line, rgba(128,128,128,0.14))',
                              fontSize: 12,
                            }}
                          >
                            <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                              <span className="eq-pill gray" style={{ fontSize: 10.5 }}>
                                {localizeReviewKindLabel(sh.kind_label_pt, sh.kind, locale)}
                              </span>
                              <strong>{sh.project}</strong>
                              {sh.target_file && <span className="mono" style={{ color: 'var(--eq-ink-2)', fontSize: 11 }}>{sh.target_file}</span>}
                              <span style={{ marginLeft: 'auto', fontSize: 11, color: 'var(--eq-ink-3)', fontVariantNumeric: 'tabular-nums' }}>
                                {sh.model} · {(sh.duration_ms / 1000).toFixed(1)}s · ~{fmtTokens(sh.tokens_saved)} · {fmtTime(sh.created_at)}
                              </span>
                            </div>
                            {sh.summary_pt && (
                              <details style={{ marginTop: 4 }}>
                                <summary style={{ cursor: 'pointer', fontSize: 11.5, color: 'var(--eq-ink-2)' }}>
                                  {stripInlineMarkdown(sh.summary_pt)}
                                </summary>
                                {sh.findings_md && (
                                  <div
                                    className="eq-code-box"
                                    style={{
                                      fontSize: 11.5,
                                      marginTop: 6,
                                      maxHeight: 200,
                                      overflow: 'auto',
                                      whiteSpace: 'pre-wrap',
                                      fontFamily: 'var(--eq-sans)',
                                      lineHeight: 1.5,
                                    }}
                                  >
                                    {stripInlineMarkdown(sh.findings_md)}
                                  </div>
                                )}
                              </details>
                            )}
                          </div>
                        ))}
                      </div>
                    )}
                  </div>
                </details>
                <button
                  type="button"
                  className="eq-btn soft sm"
                  style={{ flexShrink: 0 }}
                  disabled={requestingWork}
                  onClick={handleRequestWorkNow}
                >
                  {requestingWork ? t('Solicitando…', 'Requesting…') : t('Pedir trabalho', 'Request work')}
                </button>
              </div>
            </div>
          )}
          {(() => {
            const q = runSearch.trim().toLowerCase();
            const visibleWorkOrders = workOrders.filter((wo) => {
              if (projectScope) {
                const repoTail = wo.repo_path ? wo.repo_path.replace(/\\/g, '/').replace(/\/+$/, '').split('/').pop() : null;
                if (!matchesProjectScope({ repoPath: wo.repo_path, project: repoTail }, projectScope)) {
                  return false;
                }
              }
              if (runBucketFilter && classifyWorkOrderFailureBucket(wo) !== runBucketFilter) {
                return false;
              }
              if (q) {
                const hay = `${runDisplayTitle(wo)} ${wo.local_model_label || ''} ${wo.local_model || ''} ${wo.error || ''} ${wo.status}`.toLowerCase();
                if (!hay.includes(q)) return false;
              }
              return true;
            });
            return (
              <>
                {runsStatus === 'loading' && workOrders.length === 0 ? (
                  <div className="eq-empty">{t('Carregando execuções…', 'Loading runs…')}</div>
                ) : runsStatus === 'error' && workOrders.length === 0 ? (
                  <div className="eq-empty" style={{ display: 'flex', flexDirection: 'column', alignItems: 'center', gap: 10 }}>
                    <span>{t('Não foi possível carregar as execuções.', 'Could not load runs.')}</span>
                    <button type="button" className="eq-btn soft sm" onClick={() => refreshWorkOrders(true, 30)}>
                      {t('Tentar de novo', 'Retry')}
                    </button>
                  </div>
                ) : visibleWorkOrders.length === 0 ? (
                  <div className="eq-empty">
                    {workOrders.length === 0
                      ? t('Nenhuma execução registrada ainda.', 'No runs yet.')
                      : t('Nenhuma execução corresponde ao filtro.', 'No runs match this filter.')}
                  </div>
                ) : (
                  visibleWorkOrders.map((wo) => {
                    const verdict = runVerdict(wo, locale, { topology, setup });
                    const lane = runLaneLabel(wo, locale);
                    const failReason = summarizeRunFailure(wo, locale);
                    return (
                      <div
                        key={wo.id}
                        className="st-row clickable"
                        role="button"
                        tabIndex={0}
                        onClick={() => setSelectedWoId(wo.id)}
                        onKeyDown={(e) => {
                          if (e.key === 'Enter' || e.key === ' ') {
                            e.preventDefault();
                            setSelectedWoId(wo.id);
                          }
                        }}
                      >
                        <div style={{ minWidth: 0, flex: 1 }}>
                          <div className="st-row-title">{runDisplayTitle(wo)}</div>
                          <div className="st-row-sub">
                            {providerName(wo.assigned_engine, locale)}
                            {lane ? ` · ${lane}` : ''}
                            {' · '}
                            {wo.use_worktree ? t('Cópia isolada', 'Isolated copy') : t('Nos seus arquivos', 'In your files')}
                            {' · '}
                            {fmtTime(wo.created_at)}
                            {wo.diff_lines_added + wo.diff_lines_removed > 0
                              ? ` · +${wo.diff_lines_added} −${wo.diff_lines_removed}`
                              : ''}
                            {wo.frontier_tokens_saved > 0
                              ? ` · ~${fmtTokens(wo.frontier_tokens_saved)} ${t('poupados', 'saved')}`
                              : ''}
                          </div>
                          {failReason && (
                            <div
                              style={{
                                fontSize: 11.5,
                                color: 'var(--eq-red, #c2410c)',
                                marginTop: 2,
                                overflow: 'hidden',
                                textOverflow: 'ellipsis',
                                whiteSpace: 'nowrap',
                              }}
                            >
                              {failReason}
                            </div>
                          )}
                        </div>
                        <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexShrink: 0 }}>
                          <span className={`eq-pill ${verdictPillTone(verdict.tone)}`}>{verdict.listLabel}</span>
                        </div>
                      </div>
                    );
                  })
                )}

                {(runsHasMore || (runsTotal !== null && runsTotal > workOrders.length)) && (
                  <div
                    className="st-row"
                    style={{
                      justifyContent: 'space-between',
                      background: 'var(--eq-canvas)',
                    }}
                  >
                    <span style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                      {t(
                        `Mostrando ${workOrders.length} de ${runsTotal ?? workOrders.length}`,
                        `Showing ${workOrders.length} of ${runsTotal ?? workOrders.length}`
                      )}
                    </span>
                    <button
                      type="button"
                      className="eq-btn soft sm"
                      disabled={runsLoadingMore}
                      onClick={handleLoadMoreRuns}
                    >
                      {runsLoadingMore ? t('Carregando…', 'Loading…') : t('Carregar mais', 'Load more')}
                    </button>
                  </div>
                )}
              </>
            );
          })()}
        </div>
      )}

      {/* SUB 3: AUTOMATIONS (Full CRUD + Inline Failure Reasons + Run Logs + Relay & Watchdog) */}
      {sub === 'automations' && (() => {
        const visibleTasks = projectScope
          ? tasks.filter((tk) => {
              if (!tk.repo_path) return true;
              const repoTail = tk.repo_path.replace(/\\/g, '/').replace(/\/+$/, '').split('/').pop() ?? null;
              return matchesProjectScope({ repoPath: tk.repo_path, project: repoTail }, projectScope);
            })
          : tasks;
        return (
          <div style={{ display: 'flex', flexDirection: 'column', gap: 18 }}>
            <div className="st-panel">
              <div className="st-row" style={{ flexWrap: 'wrap', gap: 10, alignItems: 'flex-start' }}>
                <div className="st-row-left" style={{ flex: '1 1 220px', minWidth: 0 }}>
                  <div style={{ minWidth: 0 }}>
                    <div className="st-row-title">{t('Rotinas agendadas', 'Scheduled routines')}</div>
                    <div className="st-row-sub">
                      {t(
                        'Automações rodando por script ou GPU local antes de acionar modelos pagos.',
                        'Automations running via scripts or local GPU before invoking paid models.'
                      )}
                    </div>
                  </div>
                </div>
                <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                  <button
                    type="button"
                    className="eq-btn soft sm"
                    onClick={async () => {
                      const res = await api.tasksImport();
                      const synced = res.synced ?? 0;
                      if (res.imported > 0 && synced > 0) {
                        onToast(
                          t(
                            `${tn(res.imported, ['nova rotina importada', 'novas rotinas importadas'], ['new routine imported', 'new routines imported'])} · ${tn(synced, ['existente preservada', 'existentes preservadas'], ['existing preserved', 'existing preserved'])}.`,
                            `${tn(res.imported, ['nova rotina importada', 'novas rotinas importadas'], ['new routine imported', 'new routines imported'])} · ${tn(synced, ['existente preservada', 'existentes preservadas'], ['existing preserved', 'existing preserved'])}.`
                          )
                        );
                      } else if (res.imported > 0) {
                        onToast(
                          t(
                            `${tn(res.imported, ['rotina importada', 'rotinas importadas'], ['routine imported', 'routines imported'])} do Claude/Codex.`,
                            `${tn(res.imported, ['rotina importada', 'rotinas importadas'], ['routine imported', 'routines imported'])} from Claude/Codex.`
                          )
                        );
                      } else if (synced > 0) {
                        onToast(
                          t(
                            `Nenhuma rotina nova · ${tn(synced, ['existente preservada', 'existentes preservadas'], ['existing preserved', 'existing preserved'])}.`,
                            `No new routines · ${tn(synced, ['existente preservada', 'existentes preservadas'], ['existing preserved', 'existing preserved'])}.`
                          )
                        );
                      } else {
                        onToast(
                          t(
                            'Nenhuma rotina encontrada no Claude/Codex.',
                            'No routines found in Claude/Codex.'
                          )
                        );
                      }
                      invalidateCachedPrefix('tasks');
                      await loadAll(true);
                    }}
                  >
                    {t('Importar do Claude/Codex', 'Import from Claude/Codex')}
                  </button>
                  <button
                    type="button"
                    className="eq-btn primary sm"
                    onClick={() => openRoutineModal()}
                  >
                    <Plus size={12} aria-hidden="true" /> {t('Nova rotina', 'New routine')}
                  </button>
                </div>
              </div>
              {visibleTasks.length === 0 ? (
                <div className="eq-empty">
                  {projectScope
                    ? t(`Nenhuma rotina agendada para ${projectScope.name}.`, `No scheduled routines for ${projectScope.name}.`)
                    : t('Nenhuma rotina cadastrada ainda.', 'No scheduled routines yet.')}
                </div>
              ) : (
                visibleTasks.map((task) => {
                  const isFailed = task.last_status === 'failed' || task.last_status === 'error';
                  const taskPillClass = (status: string): string => {
                    if (status === 'failed' || status === 'error') return 'red';
                    if (status === 'ok' || status === 'succeeded') return 'green';
                    if (status === 'escalated') return 'amber';
                    if (status === 'running') return 'blue';
                    return 'gray'; // skipped / unknown
                  };
                  const taskStatusLabel = (status: string): string => {
                    if (status === 'succeeded' || status === 'ok') return t('Concluída', 'Succeeded');
                    if (status === 'failed' || status === 'error') return t('Falhou', 'Failed');
                    if (status === 'escalated') return t('Escalada', 'Escalated');
                    if (status === 'skipped') return t('Adiada', 'Skipped');
                    if (status === 'running') return t('Rodando', 'Running');
                    return status;
                  };
                  // R2-P2-04 + R3-P2-04: Merge dedicated per-task history WITH overview runs by ID,
                  // preferring the fresher/terminal snapshot so an older overview `running` row
                  // can NEVER overwrite a completed `failed`/`succeeded` row!
                  const pickFresherRun = (a: TaskRun, b: TaskRun): TaskRun => {
                    const aDone = a.status !== 'running' || Boolean(a.finished_at);
                    const bDone = b.status !== 'running' || Boolean(b.finished_at);
                    if (aDone !== bDone) return bDone ? b : a;
                    const aFin = a.finished_at || '';
                    const bFin = b.finished_at || '';
                    if (aFin !== bFin) return bFin > aFin ? b : a;
                    if ((b.output?.length ?? 0) !== (a.output?.length ?? 0)) {
                      return (b.output?.length ?? 0) > (a.output?.length ?? 0) ? b : a;
                    }
                    return b.duration_ms >= a.duration_ms ? b : a;
                  };
                  const mergedRunMap = new Map<string, TaskRun>();
                  for (const r of taskRunsById[task.id] ?? []) mergedRunMap.set(r.id, r);
                  for (const r of taskRuns) {
                    if (r.task_id !== task.id) continue;
                    const prev = mergedRunMap.get(r.id);
                    mergedRunMap.set(r.id, prev ? pickFresherRun(prev, r) : r);
                  }
                  const runsForTask = Array.from(mergedRunMap.values()).sort((a, b) =>
                    (b.started_at || '').localeCompare(a.started_at || '')
                  );
                  const failureLine = isFailed ? extractTaskFailureReason(runsForTask, task.id) : null;
                  const logsOpen = expandedTaskLogsId === task.id;
                  const isRunningThis = runningTaskIds.has(task.id);
                  return (
                    <div key={task.id} style={{ borderTop: '1px solid var(--eq-line)' }}>
                      <div className="st-row" style={{ borderTop: 'none', flexWrap: 'wrap', gap: 10 }}>
                        <div className="st-row-left" style={{ flex: '1 1 260px', minWidth: 0 }}>
                          <button
                            type="button"
                            role="switch"
                            aria-checked={task.enabled}
                            className={`eq-switch ${task.enabled ? 'on' : ''}`}
                            aria-label={t(`Alternar ${task.name}`, `Toggle ${task.name}`)}
                            onClick={async () => {
                              await api.taskToggle(task.id, !task.enabled);
                              invalidateCachedPrefix('tasks');
                              await loadAll(true);
                            }}
                          />
                          <div style={{ minWidth: 0 }}>
                            <div className="st-row-title" style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                              <span>{task.name}</span>
                              {task.last_status && (
                                <span
                                  className={`eq-pill ${taskPillClass(task.last_status)}`}
                                  style={{ fontSize: 10 }}
                                >
                                  {taskStatusLabel(task.last_status)}
                                </span>
                              )}
                            </div>
                            <div className="st-row-sub">
                              {fmtCronHuman(task.schedule, locale)} · {providerName(task.provider, locale)}
                              {task.escalate_provider ? ` → ${providerName(task.escalate_provider, locale)}` : ''}
                              {task.last_run_at ? ` · ${fmtTime(task.last_run_at)}` : ''}
                            </div>
                            {isFailed && (
                              <div
                                style={{
                                  marginTop: 4,
                                  fontSize: 11.5,
                                  color: 'var(--eq-red)',
                                  lineHeight: 1.35,
                                  wordBreak: 'break-word',
                                }}
                              >
                                {failureLine ||
                                  t(
                                    'A última execução falhou — clique em Logs para inspecionar a saída.',
                                    'Last run failed — click Logs to inspect output.'
                                  )}
                              </div>
                            )}
                          </div>
                        </div>
                        <div style={{ display: 'flex', alignItems: 'center', gap: 5, flexWrap: 'wrap' }}>
                          <button
                            type="button"
                            className="eq-btn ghost sm"
                            aria-expanded={logsOpen}
                            onClick={() => {
                              if (logsOpen) {
                                setExpandedTaskLogsId(null);
                              } else {
                                setExpandedTaskLogsId(task.id);
                                // P2-10: Fetch dedicated per-routine run history so busy routines never hide older logs
                                setTaskRunsLoadingId(task.id);
                                api
                                  .taskRuns(task.id, 20)
                                  .then((res) => {
                                    setTaskRunsById((prev) => ({ ...prev, [task.id]: res.runs ?? [] }));
                                  })
                                  .catch(() => {})
                                  .finally(() => {
                                    setTaskRunsLoadingId((cur) => (cur === task.id ? null : cur));
                                  });
                              }
                            }}
                          >
                            <Terminal size={12} aria-hidden="true" />{' '}
                            {t('Logs', 'Logs')}
                            {runsForTask.length > 0 ? ` (${runsForTask.length})` : ''}
                          </button>
                          <button
                            type="button"
                            className="eq-btn ghost sm"
                            aria-label={t(`Editar ${task.name}`, `Edit ${task.name}`)}
                            onClick={() => openRoutineModal(task)}
                          >
                            <Pencil size={12} aria-hidden="true" /> {t('Editar', 'Edit')}
                          </button>
                          <button
                            type="button"
                            className="eq-btn soft sm"
                            disabled={isRunningThis}
                            onClick={async () => {
                              if (runningTaskIds.has(task.id)) return;
                              setRunningTaskIds((prev) => new Set(prev).add(task.id));
                              try {
                                await api.taskRun(task.id);
                                onToast(t(`Rotina "${task.name}" executada.`, `Routine "${task.name}" finished.`));
                                invalidateCachedPrefix('tasks');
                                await loadAll(true);
                                const perTask = await api.taskRuns(task.id, 20).catch(() => null);
                                if (perTask) {
                                  setTaskRunsById((prev) => ({ ...prev, [task.id]: perTask.runs ?? [] }));
                                }
                                setExpandedTaskLogsId(task.id);
                              } catch (err) {
                                onToast(err instanceof Error ? err.message : t('Falha ao rodar rotina.', 'Routine run failed.'));
                              } finally {
                                setRunningTaskIds((prev) => {
                                  const next = new Set(prev);
                                  next.delete(task.id);
                                  return next;
                                });
                              }
                            }}
                          >
                            <Play size={12} aria-hidden="true" />{' '}
                            {isRunningThis ? t('Rodando…', 'Running…') : t('Rodar', 'Run')}
                          </button>
                          {confirmDeleteTaskId === task.id ? (
                            <div style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                              <button
                                type="button"
                                className="eq-btn danger sm"
                                onClick={async () => {
                                  try {
                                    await api.taskDelete(task.id);
                                    setConfirmDeleteTaskId(null);
                                    onToast(t('Rotina removida.', 'Routine deleted.'));
                                    invalidateCachedPrefix('tasks');
                                    await loadAll(true);
                                  } catch (err) {
                                    onToast(err instanceof Error ? err.message : t('Erro ao remover rotina.', 'Failed to delete routine.'));
                                  }
                                }}
                              >
                                {t('Confirmar', 'Delete')}
                              </button>
                              <button
                                ref={confirmDeleteCancelRef}
                                type="button"
                                className="eq-btn ghost sm"
                                onClick={() => setConfirmDeleteTaskId(null)}
                              >
                                {t('Cancelar', 'Cancel')}
                              </button>
                            </div>
                          ) : (
                            <button
                              type="button"
                              className="st-icon-btn"
                              aria-label={t(`Remover ${task.name}`, `Delete ${task.name}`)}
                              onClick={() => setConfirmDeleteTaskId(task.id)}
                            >
                              <Trash2 size={13} aria-hidden="true" />
                            </button>
                          )}
                        </div>
                      </div>

                      {logsOpen && (
                        <div
                          style={{
                            padding: '10px 16px 14px',
                            background: 'var(--eq-canvas)',
                            borderTop: '1px solid var(--eq-line)',
                            display: 'flex',
                            flexDirection: 'column',
                            gap: 8,
                          }}
                        >
                          <div style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--eq-ink-2)' }}>
                            {t('Histórico recente de execuções', 'Recent run logs')}
                          </div>
                          {taskRunsLoadingId === task.id && runsForTask.length === 0 ? (
                            <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                              {t('Carregando histórico…', 'Loading run history…')}
                            </div>
                          ) : runsForTask.length === 0 ? (
                            <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                              {t('Nenhuma execução registrada ainda — clique em Rodar para testar agora.', 'No runs recorded yet — click Run to test now.')}
                            </div>
                          ) : (
                            runsForTask.slice(0, 6).map((run) => {
                              const runErr = run.status === 'failed' || run.status === 'error';
                              return (
                                <div
                                  key={run.id}
                                  style={{
                                    padding: '8px 10px',
                                    borderRadius: 8,
                                    background: 'var(--eq-card)',
                                    border: `1px solid ${runErr ? 'var(--eq-fail-line)' : 'var(--eq-line)'}`,
                                  }}
                                >
                                  <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 8, flexWrap: 'wrap', fontSize: 11.5 }}>
                                    <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                                      <span className={`eq-pill ${taskPillClass(run.status)}`} style={{ fontSize: 10 }}>
                                        {taskStatusLabel(run.status)}
                                      </span>
                                      <span style={{ fontWeight: 500 }}>{providerName(run.provider_used, locale)}</span>
                                      <span style={{ color: 'var(--eq-ink-3)' }}>
                                        · {fmtRunDuration(run.duration_ms, isEn)}
                                      </span>
                                      {run.frontier_tokens_saved > 0 && (
                                        <span style={{ color: 'var(--eq-ok)' }}>
                                          · ~{fmtTokens(run.frontier_tokens_saved)} {t('poupados', 'saved')}
                                        </span>
                                      )}
                                    </span>
                                    <span style={{ color: 'var(--eq-ink-3)', fontSize: 11 }}>
                                      {fmtTime(run.started_at)}
                                    </span>
                                  </div>
                                  {run.output?.trim() && (
                                    <pre
                                      className="mono"
                                      style={{
                                        margin: '6px 0 0',
                                        padding: '7px 9px',
                                        borderRadius: 6,
                                        background: 'var(--eq-subtle)',
                                        fontSize: 11,
                                        maxHeight: 140,
                                        overflow: 'auto',
                                        whiteSpace: 'pre-wrap',
                                        wordBreak: 'break-word',
                                        color: runErr ? 'var(--eq-red)' : 'var(--eq-ink-2)',
                                      }}
                                    >
                                      {run.output.trim().slice(0, 1200)}
                                    </pre>
                                  )}
                                </div>
                              );
                            })
                          )}
                        </div>
                      )}
                    </div>
                  );
                })
              )}
            </div>

            <MasterRelayPanel
              refreshTick={refreshTick}
              defaultRepos={availableRepos}
              hideHeaderDispatchButton={true}
              onToast={onToast}
            />
          </div>
        );
      })()}

      {/* DRAWER: SHARED BETWEEN YOUR AIs (Opened by clicking Equinox Hub node) */}
      <Overlay
        open={hubDrawerOpen}
        onClose={() => setHubDrawerOpen(false)}
        variant="drawer"
        ariaLabel={t('Compartilhado entre suas IAs', 'Shared between your AIs')}
      >
        <div className="st-drawer-head">
          <div>
            <h3 className="st-drawer-title">{t('Compartilhado entre suas IAs', 'Shared between your AIs')}</h3>
            <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
              {t('Travas de arquivo e recados entregues automaticamente.', 'File locks and notes delivered automatically.')}
            </div>
          </div>
          <button
            type="button"
            className="st-icon-btn"
            aria-label={t('Fechar', 'Close')}
            onClick={() => setHubDrawerOpen(false)}
          >
            <X size={14} aria-hidden="true" />
          </button>
        </div>
        <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 16 }}>
          <div className="st-panel">
            <div className="st-row">
              <div className="st-row-left">
                <div className="st-row-icon">
                  <Lock size={14} aria-hidden="true" />
                </div>
                <div>
                  <div className="st-row-title">
                    {t('Arquivos em uso', 'Files in use')} ({orch?.leases.length ?? 0})
                  </div>
                  <div className="st-row-sub">
                    {t(
                      'Impede duas IAs de editarem o mesmo arquivo juntas.',
                      'Prevents two AIs from editing the same file simultaneously.'
                    )}
                  </div>
                </div>
              </div>
              <button
                type="button"
                className="eq-btn soft sm"
                onClick={() => {
                  setHubDrawerOpen(false);
                  resetLeaseModalState();
                  setLeaseModal(true);
                }}
              >
                {t('+ Reservar', '+ Lock')}
              </button>
            </div>
            {(orch?.leases.length ?? 0) === 0 ? (
              <div className="eq-empty" style={{ padding: 14 }}>
                {t('Nenhum arquivo reservado agora.', 'No files locked right now.')}
              </div>
            ) : (
              orch!.leases.slice(0, 12).map((l) => (
                <div key={l.id} className="st-row">
                  <div style={{ minWidth: 0 }}>
                    <div className="mono" style={{ fontSize: 12.5, fontWeight: 600 }}>
                      {l.file_pattern}
                    </div>
                    <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                      {providerName(l.holder_provider, locale)} · {l.repo_path}
                    </div>
                  </div>
                  <button
                    type="button"
                    className="eq-btn ghost sm"
                    onClick={async () => {
                      await api.orchestratorLeaseRelease(l.id);
                      await loadAll(true);
                    }}
                  >
                    {t('Liberar', 'Release')}
                  </button>
                </div>
              ))
            )}
          </div>

          <div className="st-panel">
            <div className="st-row">
              <div className="st-row-left">
                <div className="st-row-icon">
                  <Sparkles size={14} aria-hidden="true" />
                </div>
                <div>
                  <div className="st-row-title">
                    {t('Bastões aguardando', 'Waiting handoffs')} ({hubHandoffs.length})
                  </div>
                  <div className="st-row-sub">
                    {t(
                      'Passagens de contexto prontas para continuar em outra IA.',
                      'Context handoffs ready to resume in another AI.'
                    )}
                  </div>
                </div>
              </div>
            </div>
            {hubHandoffs.length === 0 ? (
              <div className="eq-empty" style={{ padding: 14 }}>
                {t('Nenhum bastão aguardando agora.', 'No handoffs waiting right now.')}
              </div>
            ) : (
              <>
                {(showAllHandoffs ? hubHandoffs : hubHandoffs.slice(0, 12)).map((h) => (
                  <div key={h.id} className="st-row">
                    <div style={{ minWidth: 0, flex: 1 }}>
                      <div style={{ fontSize: 13, fontWeight: 500 }}>
                        {h.project}{' '}
                        <span style={{ color: 'var(--eq-ink-3)', fontSize: 11.5 }}>
                          ({providerName(h.source_provider, locale)} → {providerName(h.target_provider, locale)})
                        </span>
                      </div>
                      <div
                        style={{
                          fontSize: 12,
                          color: 'var(--eq-ink-3)',
                          marginTop: 2,
                          overflow: 'hidden',
                          textOverflow: 'ellipsis',
                          whiteSpace: 'nowrap',
                        }}
                      >
                        {h.pending_next_steps || h.title}
                      </div>
                    </div>
                    <div style={{ display: 'flex', gap: 4, flexShrink: 0 }}>
                      <button
                        type="button"
                        className="eq-btn soft sm"
                        onClick={async () => {
                          // P0-04: Read-only copy — NEVER mutate handoff ownership via handoffClaim on Copy!
                          const text = (h.resume_prompt || h.pending_next_steps || h.title || '').trim();
                          if (!text) {
                            onToast(t('Bastão sem texto de retomada.', 'Handoff has no resume prompt text.'));
                            return;
                          }
                          try {
                            if (!navigator.clipboard?.writeText) throw new Error('clipboard_unavailable');
                            await navigator.clipboard.writeText(text);
                            onToast(t('Prompt de retomada copiado.', 'Resume prompt copied.'));
                          } catch {
                            setCopyFallback({
                              title: t('Copiar prompt de retomada', 'Copy resume prompt'),
                              text,
                            });
                          }
                        }}
                      >
                        <Copy size={11} aria-hidden="true" /> {t('Copiar', 'Copy')}
                      </button>
                      <button
                        type="button"
                        className="eq-btn ghost sm"
                        onClick={async () => {
                          try {
                            await api.handoffComplete(h.id);
                            setHubHandoffs((prev) => prev.filter((x) => x.id !== h.id));
                            await loadAll(true);
                          } catch (err) {
                            onToast(
                              err instanceof Error
                                ? err.message
                                : t('Erro ao concluir bastão.', 'Could not complete handoff.')
                            );
                          }
                        }}
                      >
                        {t('Concluir', 'Done')}
                      </button>
                    </div>
                  </div>
                ))}
                {hubHandoffs.length > 12 && (
                  <div className="st-row" style={{ justifyContent: 'center', background: 'var(--eq-canvas)' }}>
                    <button
                      type="button"
                      className="eq-btn ghost sm"
                      onClick={() => setShowAllHandoffs((v) => !v)}
                    >
                      {showAllHandoffs
                        ? t('Mostrar menos', 'Show less')
                        : t(`Mostrar todos os ${hubHandoffs.length}`, `Show all ${hubHandoffs.length}`)}
                    </button>
                  </div>
                )}
              </>
            )}
          </div>

          <div className="st-panel">
            <div className="st-row">
              <div className="st-row-left">
                <div className="st-row-icon">
                  <Mail size={14} aria-hidden="true" />
                </div>
                <div>
                  <div className="st-row-title">
                    {t('Recados entre IAs', 'Cross-AI messages')} (
                    {t(
                      `${topology?.hub.unread_messages ?? (orch?.messages ?? []).filter((m) => m.status === 'unread').length} não lidos · ${orch?.messages.length ?? 0} recentes`,
                      `${topology?.hub.unread_messages ?? (orch?.messages ?? []).filter((m) => m.status === 'unread').length} unread · ${orch?.messages.length ?? 0} recent`
                    )}
                    )
                  </div>
                  <div className="st-row-sub">
                    {t(
                      'Avisos entregues automaticamente no início de cada sessão.',
                      'Notes delivered automatically at the start of each AI session.'
                    )}
                  </div>
                </div>
              </div>
              <div style={{ display: 'flex', gap: 6, flexShrink: 0 }}>
                {(orch?.messages ?? []).some((m) => m.status === 'unread') && (
                  <button
                    type="button"
                    className="eq-btn ghost sm"
                    disabled={markingAllRead}
                    onClick={async () => {
                      const unread = (orch?.messages ?? []).filter((m) => m.status === 'unread');
                      if (unread.length === 0) return;
                      setMarkingAllRead(true);
                      try {
                        // P1-03: Count ONLY confirmed acknowledgements and report partial/full failures honestly!
                        const results = await Promise.allSettled(
                          unread.map((m) => api.orchestratorMessageAck(m.id, m.delivery_generation))
                        );
                        let confirmed = 0;
                        let failed = 0;
                        for (const r of results) {
                          if (r.status === 'fulfilled' && r.value && r.value.ok !== false) {
                            confirmed += 1;
                          } else {
                            failed += 1;
                          }
                        }
                        if (failed === 0 && confirmed > 0) {
                          onToast(
                            t(
                              `${tn(confirmed, ['recado marcado como lido', 'recados marcados como lidos'], ['note marked read', 'notes marked read'])}.`,
                              `${tn(confirmed, ['recado marcado como lido', 'recados marcados como lidos'], ['note marked read', 'notes marked read'])}.`
                            )
                          );
                        } else if (confirmed > 0) {
                          onToast(
                            t(
                              `${confirmed} de ${unread.length} recados marcados como lidos (${failed} falharam).`,
                              `Marked ${confirmed} of ${unread.length} notes read (${failed} failed).`
                            )
                          );
                        } else {
                          onToast(
                            t(
                              'Não foi possível marcar os recados como lidos — atualizando lista.',
                              'Could not mark notes as read — refreshing list.'
                            )
                          );
                        }
                        await loadAll(true);
                      } finally {
                        setMarkingAllRead(false);
                      }
                    }}
                  >
                    {markingAllRead ? '…' : t('Marcar lidos', 'Mark read')}
                  </button>
                )}
                <button
                  type="button"
                  className="eq-btn soft sm"
                  onClick={() => {
                    setHubDrawerOpen(false);
                    setMsgModal(true);
                  }}
                >
                  {t('+ Recado', '+ Note')}
                </button>
              </div>
            </div>
            {(orch?.messages.length ?? 0) === 0 ? (
              <div className="eq-empty" style={{ padding: 14 }}>
                {t('Nenhum recado pendente.', 'No pending notes.')}
              </div>
            ) : (
              <>
                {(showAllHubMsgs ? orch!.messages : orch!.messages.slice(0, 12)).map((m) => {
                const isLong = m.body.length > 140;
                const isExpanded = Boolean(expandedMsgs[m.id]);
                return (
                  <div key={m.id} className="st-row">
                    <div style={{ minWidth: 0, flex: 1 }}>
                      <div style={{ fontSize: 13, fontWeight: 500 }}>
                        {m.subject}{' '}
                        <span style={{ color: 'var(--eq-ink-3)', fontSize: 11.5 }}>
                          ({providerName(m.from_provider, locale)} → {providerName(m.to_provider, locale)})
                        </span>
                      </div>
                      <div
                        style={{
                          fontSize: 12,
                          color: 'var(--eq-ink-3)',
                          marginTop: 2,
                          whiteSpace: isExpanded ? 'pre-wrap' : 'nowrap',
                          overflow: 'hidden',
                          textOverflow: 'ellipsis',
                        }}
                      >
                        {isExpanded || !isLong ? m.body : `${m.body.slice(0, 140).replace(/\s+/g, ' ')}…`}
                      </div>
                      {isLong && (
                        <button
                          type="button"
                          className="eq-btn ghost sm"
                          style={{ padding: '1px 6px', fontSize: 11, marginTop: 4 }}
                          onClick={() => setExpandedMsgs((prev) => ({ ...prev, [m.id]: !prev[m.id] }))}
                        >
                          {isExpanded ? t('Recolher', 'Show less') : t('Expandir', 'Show more')}
                        </button>
                      )}
                    </div>
                    {m.status === 'unread' && (
                      <button
                        type="button"
                        className="eq-btn ghost sm"
                        onClick={async () => {
                          try {
                            await api.orchestratorMessageAck(m.id, m.delivery_generation);
                          } catch (err) {
                            onToast(
                              err instanceof Error
                                ? err.message
                                : t('A mensagem mudou — recarregando.', 'Message changed — refreshing.')
                            );
                          }
                          await loadAll(true);
                        }}
                      >
                        {t('Lido', 'Read')}
                      </button>
                    )}
                  </div>
                );
              })}
                {orch!.messages.length > 12 && (
                  <div className="st-row" style={{ justifyContent: 'center', background: 'var(--eq-canvas)' }}>
                    <button
                      type="button"
                      className="eq-btn ghost sm"
                      onClick={() => setShowAllHubMsgs((v) => !v)}
                    >
                      {showAllHubMsgs
                        ? t('Mostrar menos', 'Show less')
                        : t(`Mostrar todos os ${orch!.messages.length}`, `Show all ${orch!.messages.length}`)}
                    </button>
                  </div>
                )}
              </>
            )}
          </div>
        </div>
      </Overlay>

      {/* DRAWER: PROOF-FIRST RUN INSPECTOR (Verdict -> Proof -> Full Diff -> Disclosures -> Sticky Footer) */}
      <Overlay
        open={Boolean(selectedWo)}
        onClose={() => setSelectedWoId(null)}
        variant="drawer"
        style={{ width: 'min(760px, 100vw)' }}
        ariaLabel={selectedWo ? `${t('Execução', 'Run')}: ${runDisplayTitle(selectedWo)}` : t('Detalhes da execução', 'Run details')}
      >
        {selectedWo &&
          (() => {
            const verdict = runVerdict(selectedWo, locale, { topology, setup });
            const repoName = repoBaseName(selectedWo.repo_path);
            const shortRepoName = repoName.length > 22 ? `${repoName.slice(0, 20)}…` : repoName;
            const pendingKind = woPendingById[selectedWo.id] ?? null;
            const isPendingThis = pendingKind !== null;
            const isApplied = selectedWo.status === 'applied';
            const canSend =
              !isApplied &&
              selectedWo.status !== 'running' &&
              selectedWo.status !== 'queued' &&
              Boolean(verdict.actionTargetId);
            const woDiffKey = fullDiffKey(selectedWo);
            const loadedFull = fullDiffByWoId[woDiffKey] ?? null;
            const hashDiverged = loadedFull?.hash_matches === false;
            const canApply = verdict.action === 'apply' && !isPendingThis && !hashDiverged;
            const isStoredTruncated = Boolean(selectedWo.git_diff?.endsWith('\n…[truncated]'));
            const activeDiffRaw = loadedFull ? loadedFull.full_diff : (selectedWo.git_diff ?? '');
            const diffIsStillTruncated = loadedFull ? !loadedFull.complete : isStoredTruncated;
            const diffSections = activeDiffRaw.trim() ? parseUnifiedDiff(activeDiffRaw) : [];
            const totalDiffLines = diffSections.reduce((acc, s) => acc + s.lines.length, 0);
            const diffLineCap = showAllDiff ? Infinity : 600;
            let renderedLines = 0;

            const checkStatusLabel =
              selectedWo.verify_passed === true
                ? t('Passou', 'Passed')
                : selectedWo.verify_passed === false
                  ? t('Falhou', 'Failed')
                  : t('Não rodou', 'Not run');

            return (
              <div
                style={{ display: 'flex', flexDirection: 'column', height: '100%' }}
                onKeyDown={(e) => {
                  if ((e.metaKey || e.ctrlKey) && e.key === 'Enter' && canApply) {
                    e.preventDefault();
                    handleApplyWorkOrder(selectedWo);
                  }
                }}
              >
                {/* 1. Head: 2-line wrapping title + calm subline */}
                <div className="st-drawer-head">
                  <div style={{ minWidth: 0 }}>
                    <h3
                      className="st-drawer-title"
                      style={{
                        display: '-webkit-box',
                        WebkitLineClamp: 2,
                        WebkitBoxOrient: 'vertical',
                        overflow: 'hidden',
                        lineHeight: 1.3,
                      }}
                    >
                      {runDisplayTitle(selectedWo)}
                    </h3>
                    <div style={{ fontSize: 12, color: 'var(--eq-ink-3)', marginTop: 3 }}>
                      {providerName(selectedWo.assigned_engine, locale)} ·{' '}
                      {fmtRunDuration(selectedWo.duration_ms, isEn)} ·{' '}
                      {fmtClockTime(selectedWo.created_at, isEn)}
                    </div>
                  </div>
                  <button
                    type="button"
                    className="st-icon-btn"
                    aria-label={t('Fechar', 'Close')}
                    onClick={() => setSelectedWoId(null)}
                  >
                    <X size={14} aria-hidden="true" />
                  </button>
                </div>

                {/* Scrollable Proof Body */}
                <div
                  className="st-drawer-body"
                  style={{ display: 'flex', flexDirection: 'column', gap: 16, flex: 1 }}
                >
                  {/* 2. Verdict sentence (Action lives in sticky footer AFTER the diff!) */}
                  <div className={`eq-verdict ${verdict.tone}`}>
                    <div style={{ minWidth: 0 }}>
                      <div className="eq-verdict-title">{verdict.title}</div>
                      {verdict.sub && <div className="eq-verdict-sub">{verdict.sub}</div>}
                    </div>
                  </div>

                  {/* 3. Proof: 3 calm facts */}
                  <dl className="eq-proof">
                    <div>
                      <dt>{t('Mudanças', 'Changes')}</dt>
                      <dd style={{ fontVariantNumeric: 'tabular-nums' }}>
                        {selectedWo.diff_lines_added + selectedWo.diff_lines_removed > 0
                          ? t(
                              `+${selectedWo.diff_lines_added} −${selectedWo.diff_lines_removed} linhas`,
                              `+${selectedWo.diff_lines_added} −${selectedWo.diff_lines_removed} lines`
                            )
                          : t('Sem alterações de arquivo', 'No file changes')}
                      </dd>
                    </div>
                    <div>
                      <dt>{t('Conferência', 'Check')}</dt>
                      <dd>
                        <div>{checkStatusLabel}</div>
                        {selectedWo.verify_cmd && (
                          <div
                            className="mono"
                            style={{
                              fontSize: 11,
                              color: 'var(--eq-ink-3)',
                              marginTop: 2,
                              fontWeight: 400,
                            }}
                          >
                            {selectedWo.verify_cmd}
                          </div>
                        )}
                      </dd>
                    </div>
                    <div>
                      <dt>{t('Onde trabalhou', 'Where it worked')}</dt>
                      <dd>
                        <div>
                          {selectedWo.use_worktree
                            ? t('Em uma cópia isolada', 'In an isolated copy')
                            : t('Direto nos seus arquivos', 'Directly in your files')}
                        </div>
                        {repoName && (
                          <div className="mono" style={{ fontSize: 11, color: 'var(--eq-ink-3)', marginTop: 2, fontWeight: 400 }}>
                            {repoName}
                          </div>
                        )}
                      </dd>
                    </div>
                  </dl>

                  {/* 4. What changed: full-height per-file diff + M12-08 explicit truncation disclosure & full-patch fetch */}
                  <div>
                    <div className="st-section-label" style={{ marginBottom: 8 }}>
                      {t('O que mudou', 'What changed')}
                    </div>

                    {diffIsStillTruncated && (
                      <div
                        className="st-panel-pad"
                        style={{
                          marginBottom: 10,
                          padding: '10px 12px',
                          background: 'var(--eq-amber-bg)',
                          borderColor: 'var(--eq-amber)',
                          display: 'flex',
                          alignItems: 'center',
                          justifyContent: 'space-between',
                          gap: 10,
                          flexWrap: 'wrap',
                        }}
                      >
                        <span style={{ fontSize: 12.5, color: 'var(--eq-ink-1)', lineHeight: 1.4 }}>
                          {loadedFull
                            ? loadedFull.source === 'stored_inplace'
                              ? t(
                                  'Prévia truncada em 32k caracteres — esta execução rodou direto nos seus arquivos sem cópia isolada.',
                                  'Stored preview truncated at 32k chars — this run edited your files in place without an isolated copy.'
                                )
                              : t(
                                  'Prévia truncada em 32k caracteres — a cópia isolada não está mais disponível para leitura completa.',
                                  'Stored preview truncated at 32k chars — the isolated copy is no longer available to load the full patch.'
                                )
                            : t(
                                'Prévia truncada em 32k caracteres — pode não mostrar o patch completo.',
                                'Stored preview truncated at 32k chars — may not show the full patch.'
                              )}
                        </span>
                        {!loadedFull && (
                          <button
                            type="button"
                            className="eq-btn soft sm"
                            disabled={fullDiffLoadingId === woDiffKey}
                            onClick={() => handleLoadFullDiff(selectedWo)}
                          >
                            {fullDiffLoadingId === woDiffKey
                              ? t('Carregando patch…', 'Loading full patch…')
                              : t('Carregar patch completo verificado', 'Load full verified patch')}
                          </button>
                        )}
                      </div>
                    )}

                    {loadedFull && loadedFull.complete && (
                      <div
                        className="st-panel-pad"
                        style={{
                          marginBottom: 10,
                          padding: '8px 12px',
                          background:
                            loadedFull.hash_matches === false ? 'var(--eq-red-bg, var(--eq-amber-bg))' : 'var(--eq-canvas)',
                          fontSize: 12,
                          color:
                            loadedFull.hash_matches === false
                              ? 'var(--eq-red)'
                              : loadedFull.hash_matches === true
                                ? 'var(--eq-green)'
                                : 'var(--eq-ink-2)',
                        }}
                      >
                        {loadedFull.hash_matches === true
                          ? t(
                              `Patch completo carregado (${Math.ceil(loadedFull.total_bytes / 1024)} KB) · SHA-256 verificado.`,
                              `Full patch loaded (${Math.ceil(loadedFull.total_bytes / 1024)} KB) · SHA-256 verified.`
                            )
                          : loadedFull.hash_matches === false
                            ? t(
                                'Atenção: o patch atual na cópia isolada diverge do SHA-256 verificado.',
                                'Warning: current isolated copy patch differs from the verified SHA-256.'
                              )
                            : t(
                                `Patch completo carregado (${Math.ceil(loadedFull.total_bytes / 1024)} KB).`,
                                `Full patch loaded (${Math.ceil(loadedFull.total_bytes / 1024)} KB).`
                              )}
                      </div>
                    )}

                    {diffSections.length > 0 ? (
                      <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                        {diffSections.map((sec, sIdx) => {
                          if (renderedLines >= diffLineCap) return null;
                          const remaining = diffLineCap - renderedLines;
                          const visibleLines = sec.lines.slice(0, remaining);
                          renderedLines += visibleLines.length;
                          return (
                            <div key={`${sec.file}-${sIdx}`} className="eq-diff">
                              <div className="eq-diff-file">
                                <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                                  {sec.file}
                                </span>
                                <span style={{ fontVariantNumeric: 'tabular-nums', flexShrink: 0 }}>
                                  <span style={{ color: 'var(--eq-green)' }}>+{sec.added}</span>{' '}
                                  <span style={{ color: 'var(--eq-red)' }}>−{sec.removed}</span>
                                </span>
                              </div>
                              <div style={{ padding: '4px 0' }}>
                                {visibleLines.map((ln, lIdx) => (
                                  <div key={lIdx} className={`eq-diff-line ${ln.kind}`}>
                                    {ln.text || ' '}
                                  </div>
                                ))}
                              </div>
                            </div>
                          );
                        })}
                        {totalDiffLines > 600 && !showAllDiff && (
                          <button
                            type="button"
                            className="eq-btn soft sm"
                            style={{ alignSelf: 'flex-start' }}
                            onClick={() => setShowAllDiff(true)}
                          >
                            {diffIsStillTruncated
                              ? t(
                                  `Mostrar todas as ${totalDiffLines} linhas da prévia`,
                                  `Show all ${totalDiffLines} preview lines`
                                )
                              : t(
                                  `Mostrar todas as ${totalDiffLines} linhas`,
                                  `Show all ${totalDiffLines} lines`
                                )}
                          </button>
                        )}
                      </div>
                    ) : (
                      <div className="eq-empty" style={{ padding: 16 }}>
                        {t('Nenhum diff salvo para esta execução.', 'No diff stored for this run.')}
                      </div>
                    )}
                  </div>

                  {/* 5. Disclosures: What it did · Check output · Technical details */}
                  {selectedWo.summary && (
                    <details className="eq-more" open={selectedWo.summary.length <= 280}>
                      <summary>{t('O que fez', 'What it did')}</summary>
                      <div className="eq-more-body" style={{ fontSize: 13, color: 'var(--eq-ink-2)', whiteSpace: 'pre-wrap', lineHeight: 1.5 }}>
                        {selectedWo.summary}
                      </div>
                    </details>
                  )}

                  {selectedWo.verify_output && (
                    <details className="eq-more" open={selectedWo.verify_passed === false}>
                      <summary>{t('Saída da conferência', 'Check output')}</summary>
                      <div className="eq-more-body">
                        <pre className="eq-code-box" style={{ fontSize: 11.5, margin: 0 }}>
                          {selectedWo.verify_output}
                        </pre>
                      </div>
                    </details>
                  )}

                  <details className="eq-more">
                    <summary>{t('Detalhes técnicos', 'Technical details')}</summary>
                    <div
                      className="eq-more-body"
                      style={{
                        display: 'flex',
                        flexDirection: 'column',
                        gap: 6,
                        fontSize: 12,
                        color: 'var(--eq-ink-2)',
                      }}
                    >
                      <div>
                        <strong>{t('ID:', 'Job ID:')}</strong> <span className="mono">{selectedWo.id}</span>
                      </div>
                      {selectedWo.local_model && (
                        <div>
                          <strong>{t('Modelo:', 'Model:')}</strong> <span className="mono">{selectedWo.local_model}</span>
                        </div>
                      )}
                      <div>
                        <strong>{t('Passos:', 'Steps:')}</strong> {selectedWo.steps_taken}/{selectedWo.max_steps}
                      </div>
                      <div>
                        <strong>{t('Repositório:', 'Repository:')}</strong>{' '}
                        <span className="mono">{selectedWo.repo_path}</span>
                      </div>
                      {selectedWo.use_worktree && selectedWo.verified_patch_sha256 && (
                        <div>
                          <strong>SHA-256:</strong>{' '}
                          <span className="mono" style={{ wordBreak: 'break-all' }}>
                            {selectedWo.verified_patch_sha256}
                          </span>
                        </div>
                      )}
                      {selectedWo.frontier_tokens_saved > 0 && (
                        <div>
                          <strong>{t('Tokens poupados:', 'Tokens saved:')}</strong>{' '}
                          ~{fmtTokens(selectedWo.frontier_tokens_saved)}
                        </div>
                      )}
                      {selectedWo.error && (
                        <div>
                          <strong>{t('Erro bruto:', 'Raw error:')}</strong>{' '}
                          <span className="mono" style={{ color: 'var(--eq-red)' }}>
                            {selectedWo.error}
                          </span>
                        </div>
                      )}
                    </div>
                  </details>

                  {/* 5b. Step-by-Step Timeline & Telemetry (Forensic Diagnostics) */}
                  {(() => {
                    const detail = woDetailById[selectedWo.id];
                    const steps = detail?.steps ?? [];
                    const diag = detail?.diagnostics;
                    const loadingDetail = woDetailLoadingId === selectedWo.id && !detail;
                    const pb = diag?.phase_breakdown_ms;
                    const fmtMs = (ms: number) =>
                      ms >= 1000 ? `${(ms / 1000).toFixed(1)}s` : `${ms}ms`;
                    const actorColor = (actor: string) =>
                      actor === 'local_llm'
                        ? 'var(--eq-blue, #2563eb)'
                        : actor === 'guard'
                          ? 'var(--eq-amber, #d97706)'
                          : actor === 'verifier'
                            ? 'var(--eq-green, #16a34a)'
                            : actor === 'harness'
                              ? 'var(--eq-ink-3)'
                              : 'var(--eq-ink-2)';
                    const actorLabel = (actor: string) =>
                      actor === 'local_llm'
                        ? 'LLM'
                        : actor === 'guard'
                          ? 'Guard'
                          : actor === 'verifier'
                            ? 'Verify'
                            : actor === 'harness'
                              ? 'Harness'
                              : 'Tool';
                    const copyDiag = async () => {
                      const lines = [
                        `# Equinox Run Diagnostic: ${selectedWo.id}`,
                        `- Title: ${runDisplayTitle(selectedWo)}`,
                        `- Status: ${selectedWo.status} (category: ${selectedWo.failure_category ?? 'none'}, bucket: ${diag?.failure_bucket ?? 'none'})`,
                        `- Model: ${selectedWo.local_model_label || selectedWo.local_model || 'unknown'}`,
                        `- Duration: ${fmtMs(selectedWo.duration_ms)} | Steps: ${selectedWo.steps_taken}/${selectedWo.max_steps}`,
                        `- Tokens: in=${selectedWo.local_tokens_in} out=${selectedWo.local_tokens_out} | Avg tok/s: ${diag?.avg_tok_per_sec ?? 'n/a'}`,
                        pb
                          ? `- Phases: LLM=${fmtMs(pb.llm_ms)} Tool=${fmtMs(pb.tool_ms)} Verify=${fmtMs(pb.verify_ms)} Guard=${fmtMs(pb.guard_ms)} Unaccounted=${fmtMs(pb.unaccounted_ms)}`
                          : null,
                        diag?.log_path ? `- Trace JSONL: ${diag.log_path}` : null,
                        selectedWo.error ? `- Error: ${selectedWo.error}` : null,
                        selectedWo.verify_output ? `\n## Verify output\n${selectedWo.verify_output}` : null,
                        steps.length > 0 ? '\n## Steps' : null,
                        ...steps.map(
                          (s) =>
                            `- #${s.step_no} [${actorLabel(s.actor)}] ${s.tool_name ?? ''} (${fmtMs(s.duration_ms)}): ${s.input_summary} => ${s.output_summary}`
                        ),
                      ].filter(Boolean);
                      try {
                        await navigator.clipboard.writeText(lines.join('\n'));
                        onToast(t('Diagnóstico copiado.', 'Diagnostic copied.'));
                      } catch {
                        setCopyFallback({
                          title: t('Copiar diagnóstico', 'Copy diagnostic'),
                          text: lines.join('\n'),
                        });
                      }
                    };
                    return (
                      <details className="eq-more" open={selectedWo.status === 'failed'}>
                        <summary style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8 }}>
                          <span>
                            {t('Linha do tempo & Telemetria', 'Timeline & Telemetry')}
                            {steps.length > 0 ? ` (${steps.length})` : ''}
                          </span>
                        </summary>
                        <div className="eq-more-body" style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                          <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap', fontSize: 11.5 }}>
                            {pb && (
                              <>
                                <span className="eq-pill gray" style={{ fontSize: 11, fontVariantNumeric: 'tabular-nums' }}>
                                  LLM {fmtMs(pb.llm_ms)}
                                </span>
                                <span className="eq-pill gray" style={{ fontSize: 11, fontVariantNumeric: 'tabular-nums' }}>
                                  Tools {fmtMs(pb.tool_ms)}
                                </span>
                                <span className="eq-pill gray" style={{ fontSize: 11, fontVariantNumeric: 'tabular-nums' }}>
                                  Verify {fmtMs(pb.verify_ms)}
                                </span>
                                <span className="eq-pill amber" style={{ fontSize: 11, fontVariantNumeric: 'tabular-nums' }}>
                                  Guard {fmtMs(pb.guard_ms)}
                                </span>
                              </>
                            )}
                            {diag?.avg_tok_per_sec != null && (
                              <span className="eq-pill gray" style={{ fontSize: 11, fontVariantNumeric: 'tabular-nums' }}>
                                {diag.avg_tok_per_sec.toFixed(1)} tok/s
                              </span>
                            )}
                            {selectedWo.failure_category && (
                              <span className="eq-pill amber" style={{ fontSize: 11 }}>
                                {selectedWo.failure_category}
                              </span>
                            )}
                            <button
                              type="button"
                              className="eq-btn soft sm"
                              style={{ marginLeft: 'auto', fontSize: 11, padding: '3px 8px' }}
                              onClick={copyDiag}
                            >
                              {t('Copiar diagnóstico', 'Copy diagnostic log')}
                            </button>
                          </div>
                          {diag?.log_path && (
                            <div className="mono" style={{ fontSize: 11, color: 'var(--eq-ink-3)', wordBreak: 'break-all' }}>
                              Trace: {diag.log_path}
                            </div>
                          )}
                          {loadingDetail ? (
                            <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                              {t('Carregando passos…', 'Loading steps…')}
                            </div>
                          ) : steps.length === 0 ? (
                            <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                              {t('Nenhum passo registrado nesta execução.', 'No steps recorded for this run.')}
                            </div>
                          ) : (
                            <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
                              {steps.map((s) => (
                                <div
                                  key={s.id}
                                  style={{
                                    padding: '6px 9px',
                                    borderRadius: 6,
                                    background: 'var(--eq-canvas)',
                                    border: '1px solid var(--eq-line, rgba(128,128,128,0.14))',
                                    fontSize: 11.5,
                                    display: 'flex',
                                    flexDirection: 'column',
                                    gap: 2,
                                  }}
                                >
                                  <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                                    <span className="mono" style={{ color: 'var(--eq-ink-3)', fontSize: 11 }}>
                                      #{s.step_no}
                                    </span>
                                    <span style={{ fontWeight: 600, color: actorColor(s.actor) }}>
                                      {actorLabel(s.actor)}
                                    </span>
                                    {s.tool_name && (
                                      <span className="mono" style={{ color: 'var(--eq-ink-1)' }}>
                                        {s.tool_name}
                                      </span>
                                    )}
                                    <span
                                      className="mono"
                                      style={{
                                        marginLeft: 'auto',
                                        color: 'var(--eq-ink-3)',
                                        fontVariantNumeric: 'tabular-nums',
                                      }}
                                    >
                                      {fmtMs(s.duration_ms)}
                                    </span>
                                  </div>
                                  {s.input_summary && (
                                    <div style={{ color: 'var(--eq-ink-2)', wordBreak: 'break-word' }}>
                                      {s.input_summary}
                                    </div>
                                  )}
                                  {s.output_summary && (
                                    <div
                                      className="mono"
                                      style={{
                                        fontSize: 11,
                                        color: 'var(--eq-ink-3)',
                                        whiteSpace: 'pre-wrap',
                                        wordBreak: 'break-word',
                                        maxHeight: 96,
                                        overflow: 'auto',
                                      }}
                                    >
                                      {s.output_summary}
                                    </div>
                                  )}
                                </div>
                              ))}
                            </div>
                          )}
                        </div>
                      </details>
                    );
                  })()}
                </div>

                {/* 6. Sticky Footer AFTER proof & diff (Joint lock disables both Apply & Send; disables Send if all AIs exhausted!) */}
                {(verdict.action === 'apply' || canSend || Boolean(verdict.sendDisabledReason)) && (
                  <div className="eq-drawer-footer">
                    <span style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                      {isPendingThis
                        ? pendingKind === 'apply'
                          ? t('Aplicando mudanças…', 'Applying changes…')
                          : t(`Enviando para ${verdict.actionTarget}…`, `Sending to ${verdict.actionTarget}…`)
                        : !canSend && verdict.sendDisabledReason
                          ? verdict.sendDisabledReason
                          : verdict.listLabel}
                    </span>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                      {canSend && (
                        <button
                          type="button"
                          className={`eq-btn ${verdict.action === 'send' ? 'primary' : 'soft'} sm`}
                          disabled={isPendingThis}
                          onClick={() => handleSendWorkOrder(selectedWo, verdict.actionTargetId)}
                        >
                          <Sparkles size={12} aria-hidden="true" />
                          {isPendingThis && pendingKind === 'send'
                            ? t('Enviando…', 'Sending…')
                            : t(`Enviar para ${verdict.actionTarget}`, `Send to ${verdict.actionTarget}`)}
                        </button>
                      )}
                      {verdict.action === 'apply' && hashDiverged && (
                        <button
                          type="button"
                          className="eq-btn soft sm"
                          disabled={fullDiffLoadingId === woDiffKey}
                          onClick={() => handleLoadFullDiff(selectedWo)}
                        >
                          {t('Atualizar diff', 'Refresh diff')}
                        </button>
                      )}
                      {verdict.action === 'apply' && (
                        <button
                          type="button"
                          className="eq-btn primary sm"
                          disabled={!canApply}
                          aria-label={
                            repoName
                              ? t(`Aplicar mudanças em ${repoName}`, `Apply changes to ${repoName}`)
                              : t('Aplicar mudanças', 'Apply changes')
                          }
                          title={
                            hashDiverged
                              ? t(
                                  'O patch atual na cópia isolada diverge do SHA-256 verificado.',
                                  'Current isolated copy patch differs from the verified SHA-256.'
                                )
                              : repoName
                                ? t(`Aplicar em ${repoName}`, `Apply to ${repoName}`)
                                : undefined
                          }
                          onClick={() => handleApplyWorkOrder(selectedWo)}
                        >
                          <Check size={12} aria-hidden="true" />
                          {isPendingThis && pendingKind === 'apply'
                            ? t('Aplicando…', 'Applying…')
                            : hashDiverged
                              ? t('Patch alterado — rever', 'Patch drifted — recheck')
                              : shortRepoName
                                ? t(`Aplicar em ${shortRepoName}`, `Apply to ${shortRepoName}`)
                                : t('Aplicar mudanças', 'Apply changes')}
                        </button>
                      )}
                    </div>
                  </div>
                )}
              </div>
            );
          })()}
      </Overlay>

      {/* MODAL: NEW MISSION / TEMPLATES (First tile: "Start from scratch") */}
      <Overlay
        open={partiturasOpen}
        onClose={() => setPartiturasOpen(false)}
        variant="modal-wide"
        ariaLabel={t('Nova missão', 'New mission')}
        style={{ height: 'auto' }}
      >
        <div className="st-drawer-head">
          <div>
            <h3 className="st-drawer-title">{t('Nova missão', 'New mission')}</h3>
            <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
              {t('Comece do zero ou escolha um fluxo pronto entre suas IAs.', 'Start from scratch or pick a ready multi-AI flow.')}
            </div>
          </div>
          <button
            type="button"
            className="st-icon-btn"
            aria-label={t('Fechar', 'Close')}
            onClick={() => setPartiturasOpen(false)}
          >
            <X size={14} aria-hidden="true" />
          </button>
        </div>
        <div style={{ padding: 20, overflowY: 'auto', display: 'flex', flexDirection: 'column', gap: 14 }}>
          <div className="eq-grid-2">
            {/* First Tile: Start from scratch */}
            <div
              role="button"
              tabIndex={0}
              className="st-node-card"
              style={{
                borderStyle: 'dashed',
                borderColor: 'var(--eq-line-strong)',
                background: 'var(--eq-canvas)',
              }}
              onClick={() => {
                setPartiturasOpen(false);
                setNewMissionOpen(true);
              }}
              onKeyDown={(e) => {
                if (e.key === 'Enter' || e.key === ' ') {
                  e.preventDefault();
                  setPartiturasOpen(false);
                  setNewMissionOpen(true);
                }
              }}
            >
              <div style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 14, fontWeight: 600 }}>
                <Plus size={15} aria-hidden="true" /> {t('Começar do zero', 'Start from scratch')}
              </div>
              <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', marginTop: 4 }}>
                {t(
                  'Descreva seu objetivo e o Equinox monta as etapas entre suas IAs.',
                  'Describe your goal and Equinox plans the steps across your AIs.'
                )}
              </div>
              <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap', marginTop: 10 }}>
                <span className="eq-pill gray" style={{ fontSize: 11 }}>
                  <Layers size={11} aria-hidden="true" /> {t('Personalizado', 'Custom')}
                </span>
              </div>
            </div>

            {templates.map((tpl) => {
              const chosen = selectedTpl?.id === tpl.id;
              const loc = localizeBuiltinTemplate(tpl, isEn);
              return (
                <div
                  key={tpl.id}
                  role="button"
                  tabIndex={0}
                  className="st-node-card"
                  style={{
                    borderColor: chosen ? 'var(--eq-ink-1)' : 'var(--eq-line-strong)',
                    background: chosen ? 'var(--eq-subtle)' : 'var(--eq-card)',
                  }}
                  onClick={() => setSelectedTpl(tpl)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' || e.key === ' ') {
                      e.preventDefault();
                      setSelectedTpl(tpl);
                    }
                  }}
                >
                  <div style={{ fontSize: 14, fontWeight: 600 }}>{loc.name}</div>
                  <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', marginTop: 4 }}>{loc.description}</div>
                  <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap', marginTop: 10 }}>
                    {tpl.steps.map((st, idx) => (
                      <span key={idx} className="eq-pill gray" style={{ fontSize: 11 }}>
                        {idx + 1}. {providerName(st.assigned_engine, locale)}
                      </span>
                    ))}
                  </div>
                </div>
              );
            })}
          </div>

          {selectedTpl && (
            <form
              onSubmit={handleLaunchPartitura}
              style={{
                borderTop: '1px solid var(--eq-line)',
                paddingTop: 14,
                display: 'flex',
                flexDirection: 'column',
                gap: 10,
              }}
            >
              <div style={{ fontSize: 13, fontWeight: 600 }}>
                {t(
                  `Iniciar "${localizeBuiltinTemplate(selectedTpl, false).name}"`,
                  `Launch "${localizeBuiltinTemplate(selectedTpl, true).name}"`
                )}
              </div>
              <div style={{ display: 'grid', gridTemplateColumns: '1fr 1.4fr', gap: 8 }}>
                <input
                  className="eq-input mono"
                  placeholder={t('Pasta do projeto (ex: D:\\Dev\\outfight\\Equinox)', 'Project folder (e.g. D:\\Dev\\outfight\\Equinox)')}
                  value={tplRepo}
                  onChange={(e) => setTplRepo(e.target.value)}
                  required
                />
                <input
                  className="eq-input"
                  placeholder={t('Objetivo (ex: Exportar relatório em CSV com testes)', 'Goal (e.g. Export CSV report with unit tests)')}
                  value={tplGoal}
                  onChange={(e) => setTplGoal(e.target.value)}
                  required
                />
              </div>
              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                <button type="button" className="eq-btn soft" onClick={() => setSelectedTpl(null)}>
                  {t('Cancelar', 'Cancel')}
                </button>
                <button type="submit" className="eq-btn primary" disabled={busy === 'tpl'}>
                  <Sparkles size={13} aria-hidden="true" /> {busy === 'tpl' ? t('Montando…', 'Building…') : t('Abrir no mapa', 'Open on map')}
                </button>
              </div>
            </form>
          )}
        </div>
      </Overlay>

      {/* MODAL: New Custom Mission */}
      <Overlay
        open={newMissionOpen}
        onClose={() => setNewMissionOpen(false)}
        variant="modal"
        ariaLabel={t('Nova missão do zero', 'New custom mission')}
      >
        <div className="st-drawer-head">
          <h3 className="st-drawer-title">{t('Nova missão', 'New mission')}</h3>
          <button
            type="button"
            className="st-icon-btn"
            aria-label={t('Fechar', 'Close')}
            onClick={() => setNewMissionOpen(false)}
          >
            <X size={14} aria-hidden="true" />
          </button>
        </div>
        <form
          onSubmit={handlePlanMission}
          onKeyDown={(e) => {
            if ((e.metaKey || e.ctrlKey) && e.key === 'Enter' && busy !== 'plan') {
              e.preventDefault();
              e.currentTarget.requestSubmit();
            }
          }}
          style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 10 }}
        >
          <input
            className="eq-input"
            placeholder={t('Título curto (ex: Novo checkout Stripe)', 'Short title (e.g. Stripe checkout revamp)')}
            value={mTitle}
            onChange={(e) => setMTitle(e.target.value)}
            required
          />
          <input
            className="eq-input mono"
            placeholder={t('Pasta do repositório', 'Repository path')}
            value={mRepo}
            onChange={(e) => setMRepo(e.target.value)}
            required
          />
          <textarea
            className="eq-textarea"
            placeholder={t(
              'Descreva o que precisa ser entregue — o Equinox divide em etapas entre suas IAs.',
              'Describe what needs to ship — Equinox splits the steps across your AIs.'
            )}
            value={mObj}
            onChange={(e) => setMObj(e.target.value)}
            required
          />
          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
            <button type="button" className="eq-btn soft" onClick={() => setNewMissionOpen(false)}>
              {t('Cancelar', 'Cancel')}
            </button>
            <button type="submit" className="eq-btn primary" disabled={busy === 'plan'}>
              <Sparkles size={13} aria-hidden="true" />{' '}
              {busy === 'plan'
                ? t('Planejando…', 'Planning…')
                : t(`Criar missão (${platformSubmitShortcut()})`, `Create mission (${platformSubmitShortcut()})`)}
            </button>
          </div>
        </form>
      </Overlay>

      {/* MODAL: Reserve File Lease */}
      <Overlay
        open={leaseModal}
        onClose={closeLeaseModal}
        variant="modal"
        ariaLabel={t('Reservar arquivos', 'Lock files')}
      >
        <div className="st-drawer-head">
          <h3 className="st-drawer-title">{t('Reservar arquivos', 'Lock files')}</h3>
          <button
            type="button"
            className="st-icon-btn"
            aria-label={t('Fechar', 'Close')}
            onClick={closeLeaseModal}
          >
            <X size={14} aria-hidden="true" />
          </button>
        </div>
        <form
          onSubmit={handleAcquireLease}
          onKeyDown={(e) => {
            if ((e.metaKey || e.ctrlKey) && e.key === 'Enter' && busy !== 'lease') {
              e.preventDefault();
              e.currentTarget.requestSubmit();
            }
          }}
          style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 10 }}
        >
          <div style={{ display: 'grid', gridTemplateColumns: '1fr 130px', gap: 8 }}>
            <input
              className="eq-input mono"
              placeholder={t('Pasta do repo', 'Repo path')}
              value={lRepo}
              disabled={busy === 'lease'}
              onChange={(e) => {
                // M17-04 + L18-03 + L27-01: Changing repositories advances modal generation AND
                // clears ALL repo-derived previews, warnings, and filenames!
                leaseModalGenRef.current += 1;
                setLRepo(e.target.value);
                setLPreviewPaths([]);
                setLSelectedFiles([]);
                setLUnsupportedPaths([]);
                setLGitStatusUnavailable(false);
                setLCoordinationRecorded(false);
                setLFiles('');
              }}
              required
            />
            <select
              className="eq-input"
              aria-label={t('Provedor', 'Provider')}
              value={lProvider}
              disabled={busy === 'lease'}
              onChange={(e) => {
                leaseModalGenRef.current += 1;
                setLProvider(e.target.value);
              }}
            >
              <option value="claude">Claude</option>
              <option value="codex">Codex</option>
              <option value="gemini">Antigravity</option>
              <option value="local">{t('GPU Local', 'Local GPU')}</option>
            </select>
          </div>
          {lPreviewPaths.length > 0 && (
            <div style={{ display: 'flex', flexWrap: 'wrap', gap: 6, alignItems: 'center' }} role="group" aria-label={t('Arquivos detectados', 'Detected files')}>
              <span style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                {t('Arquivos detectados:', 'Detected files:')}
              </span>
              {lPreviewPaths.map((fp) => {
                const selected = lSelectedFiles.includes(fp);
                return (
                  <button
                    key={fp}
                    type="button"
                    aria-pressed={selected}
                    disabled={busy === 'lease'}
                    className={`eq-pill ${selected ? 'blue' : 'gray'} mono`}
                    style={{ cursor: 'pointer', fontSize: 11, border: 'none' }}
                    onClick={() => {
                      leaseModalGenRef.current += 1;
                      setLSelectedFiles((prev) =>
                        prev.includes(fp) ? prev.filter((x) => x !== fp) : [...prev, fp]
                      );
                    }}
                  >
                    {fp}
                  </button>
                );
              })}
            </div>
          )}
          {lGitStatusUnavailable && (
            <div
              role="status"
              style={{
                fontSize: 11.5,
                color: 'var(--eq-amber)',
                background: 'color-mix(in srgb, var(--eq-amber) 10%, transparent)',
                border: '1px solid color-mix(in srgb, var(--eq-amber) 28%, transparent)',
                borderRadius: 8,
                padding: '6px 10px',
              }}
            >
              {lCoordinationRecorded
                ? t(
                    'Status do Git indisponível em 1+ sessão. Coordenação ativa foi registrada, mas alterações concorrentes não puderam ser verificadas automaticamente — informe abaixo os caminhos que deseja proteger.',
                    'Git status was unavailable in 1+ session. Active coordination is recorded, but concurrent edits could not be verified automatically — enter any paths to protect below.'
                  )
                : t(
                    'Status do Git indisponível em 1+ sessão — a lista detectada pode estar incompleta. Informe abaixo os arquivos ou globs que deseja proteger.',
                    'Git status was unavailable in 1+ session — detected paths may be incomplete. Enter any additional files or globs to protect below.'
                  )}
            </div>
          )}
          {lUnsupportedPaths.length > 0 && (
            <div
              role="status"
              style={{
                fontSize: 11.5,
                color: 'var(--eq-amber)',
                background: 'color-mix(in srgb, var(--eq-amber) 10%, transparent)',
                border: '1px solid color-mix(in srgb, var(--eq-amber) 28%, transparent)',
                borderRadius: 8,
                padding: '6px 10px',
              }}
            >
              {t(
                `${tn(lUnsupportedPaths.length, ['caminho não suportado ignorado', 'caminhos não suportados ignorados'], ['unsupported path skipped', 'unsupported paths skipped'])} (vazio, quebra de linha ou > 512 caracteres): ${lUnsupportedPaths[0].slice(0, 64)}${lUnsupportedPaths[0].length > 64 ? '…' : ''}`,
                `${tn(lUnsupportedPaths.length, ['caminho não suportado ignorado', 'caminhos não suportados ignorados'], ['unsupported path skipped', 'unsupported paths skipped'])} (empty, newline/NUL, or > 512 chars): ${lUnsupportedPaths[0].slice(0, 64)}${lUnsupportedPaths[0].length > 64 ? '…' : ''}`
              )}
            </div>
          )}
          <textarea
            className="eq-input mono"
            rows={lPreviewPaths.length > 0 ? 2 : 3}
            style={{ resize: 'vertical', minHeight: 56 }}
            placeholder={
              lPreviewPaths.length > 0
                ? t(
                    'Caminhos extras (1 por linha — opcional)',
                    'Extra paths/globs (1 per line — optional)'
                  )
                : t(
                    'Arquivos ou globs (1 por linha, ex:\nsrc/api.rs\nweb/src/App.tsx)',
                    'Paths or globs (1 per line, e.g.\nsrc/api.rs\nweb/src/App.tsx)'
                  )
            }
            value={lFiles}
            disabled={busy === 'lease'}
            onChange={(e) => {
              leaseModalGenRef.current += 1;
              setLFiles(e.target.value);
            }}
            required={lSelectedFiles.length === 0}
          />
          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
            <button type="button" className="eq-btn soft" onClick={closeLeaseModal}>
              {t('Cancelar', 'Cancel')}
            </button>
            <button type="submit" className="eq-btn primary" disabled={busy === 'lease'}>
              {t(`Reservar (${platformSubmitShortcut()})`, `Lock (${platformSubmitShortcut()})`)}
            </button>
          </div>
        </form>
      </Overlay>

      {/* MODAL: Send Cross-AI Note */}
      <Overlay
        open={msgModal}
        onClose={() => setMsgModal(false)}
        variant="modal"
        ariaLabel={t('Novo recado entre IAs', 'New cross-AI note')}
      >
        <div className="st-drawer-head">
          <h3 className="st-drawer-title">{t('Novo recado entre IAs', 'New cross-AI note')}</h3>
          <button
            type="button"
            className="st-icon-btn"
            aria-label={t('Fechar', 'Close')}
            onClick={() => setMsgModal(false)}
          >
            <X size={14} aria-hidden="true" />
          </button>
        </div>
        <form
          onSubmit={handleSendMsg}
          onKeyDown={(e) => {
            if ((e.metaKey || e.ctrlKey) && e.key === 'Enter' && busy !== 'msg') {
              e.preventDefault();
              e.currentTarget.requestSubmit();
            }
          }}
          style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 10 }}
        >
          <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 8 }}>
            <select
              className="eq-input"
              aria-label={t('Remetente', 'From')}
              value={msgFrom}
              onChange={(e) => setMsgFrom(e.target.value)}
            >
              <option value="claude">{t('De: Claude', 'From: Claude')}</option>
              <option value="codex">{t('De: Codex', 'From: Codex')}</option>
              <option value="gemini">{t('De: Antigravity', 'From: Antigravity')}</option>
              <option value="user">{t('De: Você', 'From: You')}</option>
            </select>
            <select
              className="eq-input"
              aria-label={t('Destinatário', 'To')}
              value={msgTo}
              onChange={(e) => setMsgTo(e.target.value)}
            >
              <option value="codex">{t('Para: Codex', 'To: Codex')}</option>
              <option value="claude">{t('Para: Claude', 'To: Claude')}</option>
              <option value="gemini">{t('Para: Antigravity', 'To: Antigravity')}</option>
              <option value="all">{t('Para: Todas', 'To: All AIs')}</option>
            </select>
          </div>
          <input
            className="eq-input"
            placeholder={t('Assunto', 'Subject')}
            value={msgSubj}
            onChange={(e) => setMsgSubj(e.target.value)}
            required
          />
          <textarea
            className="eq-textarea"
            placeholder={t(
              'Instrução, contrato ou aviso para a outra IA...',
              'Instruction, contract, or note for the receiving AI...'
            )}
            value={msgBody}
            onChange={(e) => setMsgBody(e.target.value)}
            required
          />
          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
            <button type="button" className="eq-btn soft" onClick={() => setMsgModal(false)}>
              {t('Cancelar', 'Cancel')}
            </button>
            <button type="submit" className="eq-btn primary" disabled={busy === 'msg'}>
              {t(`Enviar (${platformSubmitShortcut()})`, `Send (${platformSubmitShortcut()})`)}
            </button>
          </div>
        </form>
      </Overlay>

      {/* DRAWER: Connected Project Markdown Notes */}
      <Overlay
        open={notesDrawer}
        onClose={() => setNotesDrawer(false)}
        variant="drawer"
        ariaLabel={t('Notas .md conectadas', 'Connected .md notes')}
      >
        <div className="st-drawer-head">
          <div>
            <h3 className="st-drawer-title">{t('Notas .md conectadas', 'Connected .md notes')}</h3>
            <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
              {t(
                'Arquivos Markdown reais em disco legíveis por todas as suas IAs.',
                'Real Markdown files on disk readable by all your AIs.'
              )}
            </div>
          </div>
          <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
            {onOpenMemory && (
              <button
                type="button"
                className="eq-btn ghost sm"
                onClick={() => {
                  setNotesDrawer(false);
                  onOpenMemory();
                }}
              >
                <Brain size={12} aria-hidden="true" /> {t('Memória compartilhada', 'Shared Memory')}
              </button>
            )}
            <button
              type="button"
              className="st-icon-btn"
              aria-label={t('Fechar', 'Close')}
              onClick={() => setNotesDrawer(false)}
            >
              <X size={14} aria-hidden="true" />
            </button>
          </div>
        </div>
        <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
          <div style={{ display: 'flex', gap: 8 }}>
            <input
              className="eq-input mono"
              placeholder={t(
                'Pasta do repo (vazio = global ~/.equinox/notes)',
                'Repo path (blank = global ~/.equinox/notes)'
              )}
              value={notesRepo}
              onChange={(e) => setNotesRepo(e.target.value)}
            />
            <button type="button" className="eq-btn soft" onClick={() => loadNotes(notesRepo)}>
              {t('Abrir', 'Open')}
            </button>
          </div>

          {notesError && (
            <div
              role="alert"
              style={{
                padding: '8px 12px',
                borderRadius: 8,
                border: '1px solid var(--eq-fail-line)',
                background: 'rgba(220, 38, 38, 0.08)',
                color: 'var(--eq-red)',
                fontSize: 12,
              }}
            >
              {notesError}
            </div>
          )}

          {notes.length > 0 && (
            <div className="st-panel">
              {notes.map((n) => (
                <div
                  key={n.path}
                  className="st-row clickable"
                  role="button"
                  tabIndex={0}
                  onClick={() => {
                    setEditNoteName(n.name.replace(/\.md$/, ''));
                    setEditNoteContent(n.content);
                    setEditNoteRepo(loadedNotesRepo ?? '');
                  }}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' || e.key === ' ') {
                      e.preventDefault();
                      setEditNoteName(n.name.replace(/\.md$/, ''));
                      setEditNoteContent(n.content);
                      setEditNoteRepo(loadedNotesRepo ?? '');
                    }
                  }}
                >
                  <div style={{ minWidth: 0 }}>
                    <div className="mono" style={{ fontSize: 13, fontWeight: 600 }}>
                      {n.name}
                    </div>
                    <div
                      style={{
                        fontSize: 11.5,
                        color: 'var(--eq-ink-3)',
                        overflow: 'hidden',
                        textOverflow: 'ellipsis',
                        whiteSpace: 'nowrap',
                      }}
                    >
                      {n.content.slice(0, 80) || t('(vazia)', '(empty)')}
                    </div>
                  </div>
                  <button
                    type="button"
                    className="st-icon-btn"
                    aria-label={t('Excluir nota', 'Delete note')}
                    onClick={async (e) => {
                      e.stopPropagation();
                      if (loadedNotesRepo === null) return;
                      const ownerRepo = loadedNotesRepo;
                      const startSeq = notesSeqRef.current;
                      try {
                        await api.noteDelete(n.name, ownerRepo || undefined);
                        // R3-P1-07: Only refresh if user is STILL viewing the same loaded repo (never erase repo B's editor!)
                        if (notesSeqRef.current === startSeq && activeNotesRepoRef.current === ownerRepo) {
                          const deletingEdited = editNoteName.trim() === n.name.replace(/\.md$/, '');
                          await loadNotes(ownerRepo, deletingEdited);
                        }
                      } catch (err) {
                        onToast(err instanceof Error ? err.message : t('Erro ao excluir nota.', 'Failed to delete note.'));
                      }
                    }}
                  >
                    <Trash2 size={13} aria-hidden="true" />
                  </button>
                </div>
              ))}
            </div>
          )}

          <form onSubmit={handleSaveNote} className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
            <div className="st-section-label">
              {t('Editor Markdown', 'Markdown Editor')}
              {editNoteRepo ? ` · ${editNoteRepo}` : ''}
            </div>
            <input
              className="eq-input mono"
              placeholder={t('nome-da-nota (gera .md automaticamente)', 'note-name (.md appended automatically)')}
              value={editNoteName}
              onChange={(e) => setEditNoteName(e.target.value)}
              required
            />
            <textarea
              className="eq-textarea mono"
              style={{ minHeight: 190 }}
              placeholder={t(
                '# Decisões do projeto\n- Contrato da API\n- Pendências para o Codex...',
                '# Project decisions\n- API contract\n- Next steps for Codex...'
              )}
              value={editNoteContent}
              onChange={(e) => setEditNoteContent(e.target.value)}
            />
            <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
              <button className="eq-btn primary sm" type="submit" disabled={busy === 'note'}>
                <Check size={13} aria-hidden="true" /> {t('Salvar .md em disco', 'Save .md to disk')}
              </button>
            </div>
          </form>
        </div>
      </Overlay>

      {/* DRAWER: Mission Node Inspector */}
      <Overlay
        open={Boolean(selectedNode)}
        onClose={() => setSelectedNode(null)}
        variant="drawer"
        ariaLabel={selectedNode?.title || t('Etapa da missão', 'Mission step')}
      >
        {selectedNode && (
          <>
            <div className="st-drawer-head">
              <div>
                <h3 className="st-drawer-title">{selectedNode.title}</h3>
                <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                  {t('Motor:', 'Engine:')} {providerName(selectedNode.assigned_engine, locale)} ·{' '}
                  {statusLabel(selectedNode.status, isEn)}
                </div>
              </div>
              <button
                type="button"
                className="st-icon-btn"
                aria-label={t('Fechar', 'Close')}
                onClick={() => setSelectedNode(null)}
              >
                <X size={14} aria-hidden="true" />
              </button>
            </div>
            <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              <div className="st-panel-pad">
                <div className="st-section-label" style={{ marginBottom: 6 }}>
                  {t('Instrução da etapa', 'Step specification')}
                </div>
                <div style={{ fontSize: 13.5, whiteSpace: 'pre-wrap' }}>{selectedNode.spec}</div>
              </div>
              {selectedNode.output_summary && (
                <div className="st-panel-pad">
                  <div className="st-section-label" style={{ marginBottom: 6 }}>
                    {t('Resultado', 'Output')}
                  </div>
                  <pre className="eq-code-box">{selectedNode.output_summary}</pre>
                </div>
              )}
            </div>
          </>
        )}
      </Overlay>

      {/* DRAWER: Live Frontier AI Node Inspector (Plan, Tokens, Efficiency, Sessions) */}
      <Overlay
        open={Boolean(inspectedProviderObj)}
        onClose={() => setInspectedProvider(null)}
        variant="drawer"
        ariaLabel={
          inspectedProviderObj
            ? `${providerName(inspectedProviderObj.provider, locale)} — ${t('Trabalho ao vivo', 'Live activity')}`
            : t('Provedor', 'Provider')
        }
      >
        {inspectedProviderObj && (
          <>
            <div className="st-drawer-head">
              <div>
                <h3 className="st-drawer-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                  <span
                    style={{
                      width: 8,
                      height: 8,
                      borderRadius: '50%',
                      background: ENGINE_META[inspectedProviderObj.provider]?.color ?? 'var(--eq-ink-1)',
                    }}
                  />
                  {providerName(inspectedProviderObj.provider, locale)} — {t('Trabalho ao vivo', 'Live activity')}
                </h3>
                <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                  {inspectedProviderObj.active_count > 0
                    ? tn(
                        inspectedProviderObj.active_count,
                        ['sessão ativa', 'sessões ativas'],
                        ['active session', 'active sessions']
                      )
                    : t('Nenhuma sessão rodando agora', 'No running sessions right now')}
                  {inspectedProviderObj.owns_local_job ? t(' · Usando GPU local agora', ' · Using local GPU now') : ''}
                </div>
              </div>
              <button
                type="button"
                className="st-icon-btn"
                aria-label={t('Fechar', 'Close')}
                onClick={() => setInspectedProvider(null)}
              >
                <X size={14} aria-hidden="true" />
              </button>
            </div>
            <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              {(() => {
                const cur = (inspectedProviderObj.currency === 'BRL' ? 'BRL' : 'USD') as 'USD' | 'BRL';
                const fx = inspectedProviderObj.usd_to_brl || 5.8;
                const planUsd = inspectedProviderObj.monthly_plan_usd ?? 0;
                const roi = inspectedProviderObj.roi_multiplier ?? 0;
                return (
                  <div
                    style={{
                      display: 'grid',
                      gridTemplateColumns: 'repeat(2, 1fr)',
                      gap: 8,
                      padding: 12,
                      borderRadius: 12,
                      background: 'var(--eq-canvas)',
                      border: '1px solid var(--eq-line)',
                      fontSize: 12,
                      fontVariantNumeric: 'tabular-nums',
                    }}
                  >
                    <div>
                      <div style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>{t('Plano mensal', 'Monthly plan')}</div>
                      <div style={{ fontWeight: 600 }}>
                        {planUsd > 0 ? `${fmtMoney(planUsd, cur, fx, { decimals: 0 })}${t('/mês', '/mo')}` : t('Grátis', 'Free')}
                      </div>
                    </div>
                    <div>
                      <div style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>{t('Tokens usados (30d)', 'Tokens used (30d)')}</div>
                      <div style={{ fontWeight: 600 }}>{fmtTokens(inspectedProviderObj.tokens_30d ?? 0)}</div>
                    </div>
                    <div>
                      <div style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>{t('Custo-benefício', 'Cost efficiency')}</div>
                      <div
                        style={{
                          fontWeight: 600,
                          color: roi >= 2 ? 'var(--eq-green)' : roi >= 0.85 ? 'var(--eq-ink-1)' : 'var(--eq-amber)',
                        }}
                      >
                        {planUsd > 0 ? `${roi.toFixed(1)}×` : t('Grátis', 'Free')}
                      </div>
                    </div>
                    <div>
                      <div style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>
                        {inspectedProviderObj.weekly_data_source === 'live_telemetry'
                          ? t('Semana (medido)', 'Weekly (measured)')
                          : inspectedProviderObj.weekly_data_source === 'user_calibrated' ||
                              inspectedProviderObj.weekly_data_source === 'mcp_report'
                            ? t('Semana (calibrado)', 'Weekly (synced)')
                            : t('Semana (estimativa)', 'Weekly (estimate)')}
                      </div>
                      <div style={{ fontWeight: 600 }}>
                        {inspectedProviderObj.weekly_used_pct ?? 0}% ·{' '}
                        {localizeResetDay(inspectedProviderObj.reset_day_label_pt, locale) || '—'} · L{inspectedProviderObj.adaptive_level ?? 1}
                      </div>
                    </div>
                  </div>
                );
              })()}

              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                <button
                  type="button"
                  className="eq-btn soft sm"
                  onClick={() => {
                    setMsgTo(inspectedProviderObj.provider);
                    setInspectedProvider(null);
                    setMsgModal(true);
                  }}
                >
                  <Mail size={12} aria-hidden="true" />{' '}
                  {t(
                    `Enviar recado para ${providerName(inspectedProviderObj.provider, locale)}`,
                    `Message ${providerName(inspectedProviderObj.provider, locale)}`
                  )}
                </button>
              </div>

              {inspectedProviderObj.sessions.length === 0 ? (
                <div className="eq-empty">
                  {t(
                    `Nenhuma sessão recente detectada para ${providerName(inspectedProviderObj.provider, locale)}.`,
                    `No recent sessions detected for ${providerName(inspectedProviderObj.provider, locale)}.`
                  )}
                </div>
              ) : (
                <div className="st-panel">
                  {inspectedProviderObj.sessions.map((s) => (
                    <div key={s.id} className="st-row" style={{ alignItems: 'flex-start', gap: 10 }}>
                      <div style={{ flex: 1, minWidth: 0 }}>
                        <div className="st-row-title" style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                          <span>{localizeProjectName(s.project, locale)}</span>
                          <span
                            className={`eq-pill ${
                              s.state === 'working'
                                ? 'blue'
                                : s.state === 'needs_attention'
                                  ? 'amber'
                                  : 'gray'
                            }`}
                            style={{ fontSize: 11 }}
                          >
                            {s.state === 'working'
                              ? t('Trabalhando', 'Working')
                              : s.state === 'needs_attention'
                                ? s.waiting_for_user
                                  ? t('Aguardando você', 'Waiting on you')
                                  : t('Atenção', 'Attention')
                                : t('Em pausa', 'Idle')}
                          </span>
                          {s.dirty_files_count > 0 && (
                            <span className="eq-pill gray" style={{ fontSize: 11 }}>
                              {tn(s.dirty_files_count, ['arquivo aberto', 'arquivos abertos'], ['open file', 'open files'])}
                            </span>
                          )}
                        </div>
                        <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', marginTop: 3, lineHeight: 1.4 }}>
                          {localizeProviderText(s.activity_pt, locale)}
                        </div>
                        <div style={{ fontSize: 11, color: 'var(--eq-ink-3)', marginTop: 4, display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                          <span>{localizeRelativeAge(s.last_active_label, locale)}</span>
                          {s.git_branch && <span className="mono">· {s.git_branch}</span>}
                          {s.billable_tokens > 0 && <span>· {fmtTokens(s.billable_tokens)} tok</span>}
                          {s.repo_path && (
                            <span className="mono" style={{ opacity: 0.75 }}>
                              {s.repo_path}
                            </span>
                          )}
                        </div>
                      </div>
                    </div>
                  ))}
                </div>
              )}
            </div>
          </>
        )}
      </Overlay>

      {/* DRAWER: Live Local GPU Queue, Model, VRAM & Active Economy Controls */}
      <Overlay
        open={Boolean(gpuInspectorOpen && topology?.local_gpu)}
        onClose={() => setGpuInspectorOpen(false)}
        variant="drawer"
        ariaLabel={t('GPU Local — Execução e fila', 'Local GPU — Runs & queue')}
      >
        {topology?.local_gpu && (
          <>
            <div className="st-drawer-head">
              <div>
                <h3 className="st-drawer-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                  <Cpu size={15} color="var(--eq-green)" aria-hidden="true" />
                  {t('GPU Local — Execução e fila', 'Local GPU — Runs & queue')}
                </h3>
                <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                  <span
                    className="mono"
                    title={
                      topology.local_gpu.coder_model_label && topology.local_gpu.coder_model
                        ? topology.local_gpu.coder_model
                        : undefined
                    }
                  >
                    {topology.local_gpu.coder_model_label || topology.local_gpu.coder_model || topology.local_gpu.model}
                  </span>
                  {topology.local_gpu.dual_lane_active && topology.local_gpu.coder_model && (
                    <> · {t('Rápido:', 'Fast:')} <span className="mono">{topology.local_gpu.model}</span></>
                  )}
                  {' · '}
                  {t(
                    topology.local_gpu.pressure_summary_pt,
                    topology.local_gpu.pressure === 'protected'
                      ? `Crash guard active (${(topology.local_gpu.ram_free_mb / 1024).toFixed(1)} GB free RAM)`
                      : topology.local_gpu.pressure === 'tight'
                        ? `Tight memory (${(topology.local_gpu.ram_free_mb / 1024).toFixed(1)} GB free RAM)`
                        : topology.local_gpu.pressure === 'busy'
                          ? `Queue active (${topology.local_gpu.running_count} running, ${topology.local_gpu.queued_count} queued)`
                          : `PC smooth · Queue idle (${(topology.local_gpu.ram_free_mb / 1024).toFixed(1)} GB free RAM)`
                  )}
                </div>
              </div>
              <button
                type="button"
                className="st-icon-btn"
                aria-label={t('Fechar', 'Close')}
                onClick={() => setGpuInspectorOpen(false)}
              >
                <X size={14} aria-hidden="true" />
              </button>
            </div>
            <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              <div className="st-panel">
                <div className="st-row" style={{ background: 'var(--eq-canvas)' }}>
                  <div style={{ fontSize: 12, color: 'var(--eq-ink-2)' }}>
                    <strong>{t('Capacidade:', 'Capacity:')}</strong>{' '}
                    {t(
                      `máx. ${topology.local_gpu.max_concurrent} por vez · ${tn(topology.local_gpu.running_count, ['ativo', 'ativos'], ['running', 'running'])} · ${topology.local_gpu.queued_count} na fila`,
                      `max ${topology.local_gpu.max_concurrent} concurrent · ${topology.local_gpu.running_count} running · ${topology.local_gpu.queued_count} queued`
                    )}
                  </div>
                  <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                    {topology.local_gpu.model_placement && (
                      <span
                        className={`eq-pill ${topology.local_gpu.model_placement === 'vram_only' ? 'green' : 'blue'}`}
                        style={{ fontSize: 10.5 }}
                      >
                        {topology.local_gpu.model_placement === 'vram_only'
                          ? '100% VRAM'
                          : topology.local_gpu.model_placement === 'vram_ram'
                            ? 'VRAM + RAM'
                            : topology.local_gpu.model_placement === 'vram_ram_nvme'
                              ? 'VRAM + RAM + NVMe'
                              : t('Misto', 'Mixed')}
                      </span>
                    )}
                    <span className="mono" style={{ fontSize: 11.5, color: 'var(--eq-ink-2)' }}>
                      {topology.local_gpu.vram_free_mb != null
                        ? `${(topology.local_gpu.vram_free_mb / 1024).toFixed(1)}/${((topology.local_gpu.vram_total_mb ?? 0) / 1024).toFixed(0)} GB VRAM`
                        : `${(topology.local_gpu.ram_free_mb / 1024).toFixed(1)} GB ${t('RAM livre', 'free RAM')}`}
                    </span>
                  </div>
                </div>
                {topology.local_gpu.magnitude && (topology.local_gpu.magnitude.online || topology.local_gpu.magnitude.installed || topology.local_gpu.magnitude.coder_lane_active) && (() => {
                  const mag = topology.local_gpu.magnitude;
                  const safeDashUrl = (() => {
                    const raw = mag.dashboard_url?.trim();
                    if (raw) {
                      try {
                        const u = new URL(raw);
                        if (u.protocol === 'http:' || u.protocol === 'https:') return u.origin;
                      } catch {
                        // fallback below
                      }
                    }
                    return 'http://127.0.0.1:10100';
                  })();
                  const originLabel = (() => {
                    try {
                      const u = new URL(safeDashUrl);
                      const isLoop = u.hostname === '127.0.0.1' || u.hostname === 'localhost' || u.hostname === '[::1]';
                      return isLoop && u.port ? `:${u.port}` : u.host;
                    } catch {
                      return ':10100';
                    }
                  })();
                  return (
                  <div className="st-row">
                    <div style={{ minWidth: 0 }}>
                      <div className="st-row-title" style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 12 }}>
                        <span className={`eq-dot ${mag.online ? 'green' : 'amber'}`} />
                        <span>Magnitude ({originLabel})</span>
                        {mag.coder_lane_active && (
                          <span className="eq-pill blue" style={{ fontSize: 10 }}>
                            {t('Faixa Coder ativa', 'Coder lane active')}
                          </span>
                        )}
                      </div>
                      <div className="st-row-sub">
                        {mag.online
                          ? t(
                              `${mag.models_count} modelo(s) · ${mag.tier_summary || 'Tiering VRAM → RAM → NVMe'}`,
                              `${mag.models_count} model(s) · ${mag.tier_summary || 'VRAM → RAM → NVMe tiering'}`
                            )
                          : mag.installed
                            ? t(
                                'Instalado mas offline — inicie com `magnitude serve` para ativar MoE tiered.',
                                'Installed but offline — start with `magnitude serve` for tiered MoE.'
                              )
                            : t(
                                `Faixa Coder apontada para Magnitude (${originLabel}), mas CLI não detectado — instale em magnitude.dev e rode \`magnitude serve\`.`,
                                `Coder lane configured for Magnitude (${originLabel}), CLI not detected — install from magnitude.dev and run \`magnitude serve\`.`
                              )}
                      </div>
                    </div>
                    {mag.online && (
                      <a
                        href={safeDashUrl}
                        target="_blank"
                        rel="noopener noreferrer"
                        className="eq-btn soft sm"
                        style={{ textDecoration: 'none' }}
                      >
                        {t('Abrir ↗', 'Open ↗')}
                      </a>
                    )}
                  </div>
                  );
                })()}
              </div>

              {topology.local_gpu.active_economy &&
                (() => {
                  const ae = topology.local_gpu.active_economy!;
                  return (
                    <div className="st-panel" style={{ padding: 12, display: 'flex', flexDirection: 'column', gap: 10 }}>
                      <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                        <div style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 12.5, fontWeight: 600 }}>
                          <Zap size={13} color="var(--eq-green)" aria-hidden="true" />
                          {t('Uso da GPU ociosa e revisão automática', 'Idle GPU usage & automatic review')}
                        </div>
                        <button
                          type="button"
                          className="eq-btn primary sm"
                          disabled={busy === 'ae_trigger' || ae.running_shadow}
                          onClick={async () => {
                            setBusy('ae_trigger');
                            try {
                              const r = await api.activeEconomyTrigger(false);
                              onToast(
                                r.code === 'active_economy_shadow_triggered'
                                  ? t('Uso da GPU ociosa acionado com revisão local automática.', 'Idle GPU check triggered with automatic local review.')
                                  : t('Pedindo trabalho às IAs ativas…', 'Requesting work from active AIs…')
                              );
                              await loadTopology(true);
                            } catch (err) {
                              onToast(
                                err instanceof Error
                                  ? err.message
                                  : t('Não foi possível acionar o uso da GPU ociosa.', 'Could not trigger idle GPU check.')
                              );
                            } finally {
                              setBusy(null);
                            }
                          }}
                        >
                          <Sparkles size={11} aria-hidden="true" />{' '}
                          {ae.running_shadow ? t('Revisando diff…', 'Reviewing diff…') : t('Pedir trabalho', 'Request work')}
                        </button>
                      </div>
                      <div style={{ display: 'flex', gap: 14, flexWrap: 'wrap', fontSize: 12, color: 'var(--eq-ink-2)' }}>
                        <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, cursor: 'pointer' }}>
                          <input
                            type="checkbox"
                            checked={ae.enabled}
                            onChange={async (e) => {
                              await api.activeEconomyConfig({ enabled: e.target.checked });
                              await loadTopology(true);
                            }}
                          />
                          {t('Pedir trabalho quando ociosa', 'Request work when idle')}
                        </label>
                        <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, cursor: 'pointer' }}>
                          <input
                            type="checkbox"
                            checked={ae.shadow_copilot_enabled}
                            onChange={async (e) => {
                              await api.activeEconomyConfig({ shadow_copilot_enabled: e.target.checked });
                              await loadTopology(true);
                            }}
                          />
                          {t('Revisão local automática no git diff ($0)', 'Automatic local review on git diff ($0)')}
                        </label>
                      </div>
                      <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                        {tn(ae.total_offers_sent, ['oferta enviada', 'ofertas enviadas'], ['offer sent', 'offers sent'])} ·{' '}
                        {tn(ae.total_shadow_runs, ['revisão local', 'revisões locais'], ['local review', 'local reviews'])} · ~
                        {fmtTokens(ae.total_tokens_saved)} {t('tokens poupados', 'tokens saved')}
                      </div>
                      {ae.active_offers.length > 0 && (
                        <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                          {ae.active_offers.map((o) => (
                            <span key={o.provider} className="eq-pill green" style={{ fontSize: 11 }}>
                              {o.provider_label} ({o.project} · {o.level_code})
                            </span>
                          ))}
                        </div>
                      )}
                      {ae.recent_shadows.length > 0 && (
                        <div style={{ display: 'flex', flexDirection: 'column', gap: 8, borderTop: '1px solid var(--eq-line)', paddingTop: 8 }}>
                          {ae.recent_shadows.slice(0, 5).map((sh) => (
                            <div
                              key={sh.id}
                              style={{
                                padding: 9,
                                borderRadius: 8,
                                background: 'var(--eq-canvas)',
                                border: '1px solid var(--eq-line)',
                              }}
                            >
                              <div
                                style={{
                                  display: 'flex',
                                  justifyContent: 'space-between',
                                  alignItems: 'center',
                                  gap: 6,
                                  fontSize: 11.5,
                                  fontWeight: 600,
                                }}
                              >
                                <span>
                                  {localizeReviewKindLabel(sh.kind_label_pt, sh.kind, locale)} · {localizeProjectName(sh.project, locale)} → {providerName(sh.provider, locale)}
                                  {sh.target_file ? ` (${sh.target_file.split(/[\\/]/).pop()})` : ''}
                                </span>
                                <span style={{ color: 'var(--eq-green)', flexShrink: 0 }}>
                                  ~{fmtTokens(sh.tokens_saved)} · {(sh.duration_ms / 1000).toFixed(1)}s
                                </span>
                              </div>
                              <div
                                style={{
                                  margin: '6px 0 0',
                                  fontSize: 11.5,
                                  whiteSpace: 'pre-wrap',
                                  fontFamily: 'inherit',
                                  color: 'var(--eq-ink-2)',
                                  lineHeight: 1.45,
                                }}
                              >
                                {stripInlineMarkdown(sh.findings_md)}
                              </div>
                            </div>
                          ))}
                        </div>
                      )}
                    </div>
                  );
                })()}

              <div>
                <div className="st-section-label" style={{ marginBottom: 6 }}>
                  {t('Rodando agora na GPU', 'Running on GPU now')} (
                  {topology.local_gpu.running_jobs.length + (topology.local_gpu.arena_running ? 1 : 0)})
                </div>
                <div className="st-panel">
                  {topology.local_gpu.arena_running && (
                    <div className="st-row" style={{ background: 'var(--eq-amber-bg)' }}>
                      <div style={{ flex: 1 }}>
                        <div className="st-row-title">
                          {t('Benchmark local', 'Local benchmark')} ({topology.local_gpu.arena_percent}%)
                        </div>
                        <div className="st-row-sub">{topology.local_gpu.arena_status_pt}</div>
                      </div>
                      <span className="eq-pill amber">Arena</span>
                    </div>
                  )}
                  {topology.local_gpu.running_jobs.length === 0 && !topology.local_gpu.arena_running ? (
                    <div className="eq-empty" style={{ padding: 16 }}>
                      {t(
                        'GPU livre agora — pronta para o próximo offload gratuito ($0).',
                        'GPU idle now — ready for the next free ($0) offload.'
                      )}
                    </div>
                  ) : (
                    topology.local_gpu.running_jobs.map((job) => (
                      <div key={job.id} className="st-row" style={{ flexDirection: 'column', alignItems: 'stretch', gap: 6 }}>
                        <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 8 }}>
                          <div className="st-row-title">{job.title}</div>
                          <span className="eq-pill blue mono">
                            {t('passo', 'step')} {job.steps_taken}/{job.max_steps} · {job.elapsed_secs}s
                          </span>
                        </div>
                        <div style={{ fontSize: 12, color: 'var(--eq-ink-2)' }}>{job.last_step_pt}</div>
                        <div style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>
                          {t('Projeto:', 'Project:')} <strong>{job.project}</strong> · {t('pedido por', 'requested by')}{' '}
                          <strong>{providerName(job.requested_by, locale)}</strong> · <span className="mono">{job.id}</span>
                        </div>
                      </div>
                    ))
                  )}
                </div>
              </div>

              <div>
                <div className="st-section-label" style={{ marginBottom: 6 }}>
                  {t('Fila aguardando', 'Waiting queue')} ({topology.local_gpu.queued_jobs.length})
                </div>
                <div className="st-panel">
                  {topology.local_gpu.queued_jobs.length === 0 ? (
                    <div className="eq-empty" style={{ padding: 16 }}>
                      {t(
                        'Nenhum job na fila de espera — execução sequencial protege sua RAM/VRAM.',
                        'No queued jobs — single-flight execution protects your RAM/VRAM.'
                      )}
                    </div>
                  ) : (
                    topology.local_gpu.queued_jobs.map((q) => (
                      <div key={q.id} className="st-row">
                        <div style={{ minWidth: 0 }}>
                          <div className="st-row-title">
                            <span className="eq-pill amber" style={{ marginRight: 6 }}>
                              #{q.position}
                            </span>
                            {q.title}
                          </div>
                          <div className="st-row-sub">
                            {q.project} · {t('pedido por', 'requested by')} {providerName(q.requested_by, locale)} ·{' '}
                            {t(`aguardando há ${q.elapsed_secs}s`, `waiting ${q.elapsed_secs}s`)}
                          </div>
                        </div>
                      </div>
                    ))
                  )}
                </div>
              </div>

              {topology.local_gpu.recent_jobs.length > 0 && (
                <div>
                  <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginBottom: 6 }}>
                    <div className="st-section-label">{t('Últimas entregas na GPU local', 'Recent local GPU deliveries')}</div>
                    <button
                      type="button"
                      className="eq-btn ghost sm"
                      onClick={() => {
                        setGpuInspectorOpen(false);
                        setSub('runs');
                      }}
                    >
                      {t('Ver todas →', 'View all →')}
                    </button>
                  </div>
                  <div className="st-panel">
                    {topology.local_gpu.recent_jobs.map((r) => {
                      const isAuto = r.kind != null && r.kind !== 'work_order';
                      const pillCls = r.status === 'failed' ? 'red' : isAuto ? 'blue' : 'green';
                      return (
                        <div key={r.id} className="st-row">
                          <div style={{ minWidth: 0, flex: 1 }}>
                            <div className="st-row-title" style={{ fontSize: 12.5 }}>
                              {localizeRecentJobTitle(r.title, r.kind, locale)}
                            </div>
                            <div className="st-row-sub">
                              {localizeProjectName(r.project, locale)} · {providerName(r.requested_by, locale)}
                              {r.duration_secs > 0 ? ` · ${Number(r.duration_secs).toFixed(1)}s` : ''}
                              {r.quality_score > 0
                                ? ` · ${t('nota', 'score')} ${r.quality_score}/100`
                                : t(' · grátis ($0)', ' · free ($0)')}
                              {` · ${localizeRelativeAge(r.finished_label, locale)}`}
                              {r.tokens_saved > 0 ? ` · ~${fmtTokens(r.tokens_saved)} tok` : ''}
                            </div>
                          </div>
                          <span className={`eq-pill ${pillCls}`} style={{ fontSize: 11 }}>
                            {localizeRecentJobStatus(r.status, locale)}
                          </span>
                        </div>
                      );
                    })}
                  </div>
                </div>
              )}
            </div>
          </>
        )}
      </Overlay>

      {/* Cycle 3: Promoted Dispatch Session Modal (accessible directly from Flow header & Ctrl+K) */}
      <Overlay
        open={dispatchOpen}
        onClose={() => setDispatchOpen(false)}
        variant="modal"
        ariaLabel={t('Despachar sessão de IA', 'Dispatch AI session')}
        style={{ maxWidth: 540 }}
      >
        <div className="st-drawer-head">
          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
            <Send size={14} aria-hidden="true" />
            <h3 className="st-drawer-title">{t('Despachar nova sessão', 'Dispatch new session')}</h3>
          </div>
          <button
            type="button"
            className="st-icon-btn"
            aria-label={t('Fechar', 'Close')}
            onClick={() => setDispatchOpen(false)}
          >
            <X size={14} />
          </button>
        </div>
        <form
          className="st-modal-body"
          onSubmit={handleDispatchSession}
          onKeyDown={(e) => {
            if ((e.metaKey || e.ctrlKey) && e.key === 'Enter' && !dispatching) {
              e.preventDefault();
              e.currentTarget.requestSubmit();
            }
          }}
          style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 11 }}
        >
          <div className="eq-grid-2-resp" style={{ display: 'grid', gap: 8 }}>
            <div>
              <label htmlFor="eq-dp-target" style={{ display: 'block', fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                {t('IA de destino', 'Target AI')}
              </label>
              <select
                id="eq-dp-target"
                className="eq-input"
                value={dpTarget}
                onChange={(e) => {
                  const next = e.target.value as 'gemini' | 'codex' | 'claude' | 'local';
                  setDpTarget(next);
                  setDpModel(
                    next === 'gemini'
                      ? 'gemini-4-neon-xhigh'
                      : next === 'codex'
                        ? 'gpt-6.3-astra'
                        : next === 'claude'
                          ? 'sonnet'
                          : ''
                  );
                }}
              >
                {([
                  ['codex', 'Codex'],
                  ['claude', 'Claude'],
                  ['gemini', 'Antigravity'],
                  ['local', t('GPU Local ($0)', 'Local GPU ($0)')],
                ] as const).map(([pid, lbl]) => {
                  const eligible = isDispatchProviderEligible(pid);
                  const snap = pid !== 'local' ? resolveProviderQuotaSnapshot(pid, adaptive, topology) : null;
                  const qOut = Boolean(snap && isProviderQuotaExhausted(snap));
                  const conn =
                    pid === 'local'
                      ? true
                      : pid === 'codex'
                        ? setup?.codex_connected === true
                        : pid === 'claude'
                          ? setup?.claude_connected === true
                          : setup?.gemini_connected === true;
                  return (
                    <option key={pid} value={pid} disabled={!eligible}>
                      {lbl}
                      {!eligible
                        ? !setup
                          ? t(' (verificando…)', ' (checking…)')
                          : !conn
                            ? t(' (desconectado)', ' (not connected)')
                            : qOut
                              ? t(' (limite semanal)', ' (at weekly limit)')
                              : t(' (aguardando limites…)', ' (checking limits…)')
                        : ''}
                    </option>
                  );
                })}
              </select>
            </div>
            <div>
              <label htmlFor="eq-dp-model" style={{ display: 'block', fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                {t('Modelo (opcional)', 'Model (optional)')}
              </label>
              <input
                id="eq-dp-model"
                className="eq-input mono"
                value={dpModel}
                onChange={(e) => setDpModel(e.target.value)}
                placeholder={dpTarget === 'local' ? t('Padrão da GPU local', 'Active local GPU model') : 'gpt-6.3-astra'}
              />
            </div>
          </div>

          <div>
            <label htmlFor="eq-dp-repo" style={{ display: 'block', fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
              {t('Pasta do repositório', 'Repository path')}
            </label>
            <input
              id="eq-dp-repo"
              className="eq-input mono"
              list="eq-dispatch-repos"
              value={dpRepo}
              onChange={(e) => setDpRepo(e.target.value)}
              placeholder="d:\Dev\outfight\Equinox"
              required
            />
            {availableRepos.length > 0 && (
              <datalist id="eq-dispatch-repos">
                {availableRepos.map((r) => (
                  <option key={r.path} value={r.path}>{r.name}</option>
                ))}
              </datalist>
            )}
          </div>

          <div>
            <label htmlFor="eq-dp-title" style={{ display: 'block', fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
              {t('Título curto da tarefa', 'Short task title')}
            </label>
            <input
              id="eq-dp-title"
              className="eq-input"
              data-autofocus
              value={dpTitle}
              onChange={(e) => setDpTitle(e.target.value)}
              placeholder={t('Ex.: Revisar fluxo de checkout', 'e.g. Review checkout flow')}
              required
            />
          </div>

          <div>
            <label htmlFor="eq-dp-prompt" style={{ display: 'block', fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
              {t('Instruções', 'Instructions')}
            </label>
            <textarea
              id="eq-dp-prompt"
              className="eq-textarea"
              value={dpPrompt}
              onChange={(e) => setDpPrompt(e.target.value)}
              placeholder={t('O que a IA deve executar nesta sessão…', 'What this AI session should accomplish…')}
              required
            />
          </div>

          <label style={{ display: 'flex', alignItems: 'center', gap: 8, fontSize: 12.5, color: 'var(--eq-ink-2)', cursor: 'pointer' }}>
            <input
              type="checkbox"
              checked={dpKeepListening}
              onChange={(e) => setDpKeepListening(e.target.checked)}
            />
            <span>{t('Manter sessão ouvindo o Equinox após concluir', 'Keep session connected to Equinox after finishing')}</span>
          </label>

          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
            <button type="button" className="eq-btn soft" onClick={() => setDispatchOpen(false)}>
              {t('Cancelar', 'Cancel')}
            </button>
            <button type="submit" className="eq-btn primary" disabled={dispatching}>
              <Send size={12} aria-hidden="true" />{' '}
              {dispatching
                ? t('Despachando…', 'Dispatching…')
                : t(`Despachar agora (${platformSubmitShortcut()})`, `Dispatch now (${platformSubmitShortcut()})`)}
            </button>
          </div>
        </form>
      </Overlay>

      {/* Cycle 3: Create / Edit Scheduled Routine Modal */}
      <Overlay
        open={routineModalOpen}
        onClose={() => setRoutineModalOpen(false)}
        variant="modal"
        ariaLabel={editingTaskId ? t('Editar rotina', 'Edit routine') : t('Nova rotina agendada', 'New scheduled routine')}
        style={{ maxWidth: 540 }}
      >
        <div className="st-drawer-head">
          <h3 className="st-drawer-title">
            {editingTaskId ? t('Editar rotina', 'Edit routine') : t('Nova rotina agendada', 'New scheduled routine')}
          </h3>
          <button
            type="button"
            className="st-icon-btn"
            aria-label={t('Fechar', 'Close')}
            onClick={() => setRoutineModalOpen(false)}
          >
            <X size={14} />
          </button>
        </div>
        <form
          className="st-modal-body"
          onSubmit={handleSaveRoutine}
          onKeyDown={(e) => {
            if ((e.metaKey || e.ctrlKey) && e.key === 'Enter' && !savingRoutine) {
              e.preventDefault();
              e.currentTarget.requestSubmit();
            }
          }}
          style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 11 }}
        >
          <input
            className="eq-input"
            data-autofocus
            placeholder={t('Nome da rotina (ex.: Checar testes todo dia)', 'Routine name (e.g. Daily test check)')}
            value={rtName}
            onChange={(e) => setRtName(e.target.value)}
            required
          />
          {!editingTaskId && (
            <input
              className="eq-input"
              placeholder={t('Descrição curta (opcional)', 'Short description (optional)')}
              value={rtDesc}
              onChange={(e) => setRtDesc(e.target.value)}
            />
          )}

          <div>
            <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginBottom: 4 }}>
              <label htmlFor="eq-rt-schedule" style={{ fontSize: 11.5, color: 'var(--eq-ink-2)' }}>
                {t('Frequência (cron)', 'Schedule (cron)')}
              </label>
              <span style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>
                {fmtCronHuman(rtSchedule, locale)}
              </span>
            </div>
            <input
              id="eq-rt-schedule"
              className="eq-input mono"
              value={rtSchedule}
              onChange={(e) => setRtSchedule(e.target.value)}
              placeholder="0 9 * * *"
              required
            />
            <div style={{ display: 'flex', gap: 5, flexWrap: 'wrap', marginTop: 6 }}>
              {([
                ['*/30 * * * *', t('A cada 30m', 'Every 30m')],
                ['0 * * * *', t('A cada hora', 'Hourly')],
                ['0 9 * * *', t('Diário 09:00', 'Daily 09:00')],
                ['30 8 * * 1-5', t('Dias úteis 08:30', 'Weekdays 08:30')],
              ] as const).map(([expr, lbl]) => (
                <button
                  key={expr}
                  type="button"
                  className={`eq-btn sm ${rtSchedule === expr ? 'primary' : 'soft'}`}
                  onClick={() => setRtSchedule(expr)}
                >
                  {lbl}
                </button>
              ))}
            </div>
          </div>

          <div className="eq-grid-2-resp" style={{ display: 'grid', gap: 8 }}>
            <div>
              <label htmlFor="eq-rt-tier" style={{ display: 'block', fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                {t('Modo', 'Mode')}
              </label>
              <select
                id="eq-rt-tier"
                className="eq-input"
                value={rtTier}
                onChange={(e) => {
                  const nextTier = e.target.value as 't0_script' | 't1_local' | 't2_hybrid' | 't3_frontier';
                  setRtTier(nextTier);
                  if (nextTier === 't0_script') {
                    setRtProvider('script');
                    if (rtEscalate === 'none') setRtEscalate('');
                  } else if (nextTier === 't1_local' || nextTier === 't2_hybrid') {
                    setRtProvider('local');
                  } else if (rtProvider === 'script' || rtProvider === 'local') {
                    setRtProvider('codex');
                  }
                }}
              >
                <option value="t0_script">{t('Script (grátis)', 'Script (free)')}</option>
                <option value="t1_local">{t('GPU local ($0)', 'Local GPU ($0)')}</option>
                <option value="t2_hybrid">{t('Híbrido (GPU → Nuvem)', 'Hybrid (GPU → Cloud)')}</option>
                <option value="t3_frontier">{t('IA na nuvem', 'Cloud AI')}</option>
              </select>
            </div>
            <div>
              <label htmlFor="eq-rt-notify" style={{ display: 'block', fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                {t('Notificar', 'Notify')}
              </label>
              <select
                id="eq-rt-notify"
                className="eq-input"
                value={rtNotify}
                onChange={(e) => setRtNotify(e.target.value as 'always' | 'failed_only')}
              >
                <option value="failed_only">{t('Só se falhar', 'Only on failure')}</option>
                <option value="always">{t('Sempre', 'Always')}</option>
              </select>
            </div>
          </div>

          {rtTier === 't3_frontier' && (
            <div>
              <label htmlFor="eq-rt-provider" style={{ display: 'block', fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                {t('IA na nuvem', 'Cloud AI')}
              </label>
              <select
                id="eq-rt-provider"
                className="eq-input"
                value={rtProvider === 'claude' || rtProvider === 'codex' || rtProvider === 'gemini' ? rtProvider : 'codex'}
                onChange={(e) => setRtProvider(e.target.value as 'codex' | 'claude' | 'gemini')}
              >
                <option value="codex">Codex</option>
                <option value="claude">Claude</option>
                <option value="gemini">Antigravity</option>
              </select>
            </div>
          )}

          {(rtTier === 't0_script' || rtTier === 't2_hybrid') && (
            <div>
              <label htmlFor="eq-rt-escalate" style={{ display: 'block', fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                {t('Escalar se falhar (opcional)', 'Escalate on failure (optional)')}
              </label>
              <select
                id="eq-rt-escalate"
                className="eq-input"
                value={rtEscalate}
                onChange={(e) => setRtEscalate(e.target.value)}
              >
                {rtTier === 't2_hybrid' ? (
                  <>
                    <option value="">{t('Automático (padrão configurado)', 'Auto (configured default)')}</option>
                    <option value="none">{t('Não escalar (ficar local)', 'Do not escalate (stay local)')}</option>
                  </>
                ) : (
                  <option value="">{t('Não escalar', 'Do not escalate')}</option>
                )}
                {rtTier === 't0_script' && <option value="local">{t('GPU local', 'Local GPU')}</option>}
                <option value="codex">Codex</option>
                <option value="claude">Claude</option>
                <option value="gemini">Antigravity</option>
              </select>
            </div>
          )}

          <input
            className="eq-input mono"
            placeholder={t('Pasta do projeto (opcional)', 'Project repo path (optional)')}
            value={rtRepo}
            onChange={(e) => setRtRepo(e.target.value)}
          />

          {rtTier === 't0_script' ? (
            <input
              className="eq-input mono"
              placeholder={t('Comando shell (ex.: cargo test --quiet)', 'Shell command (e.g. cargo test --quiet)')}
              value={rtCommand}
              onChange={(e) => setRtCommand(e.target.value)}
              required
            />
          ) : (
            <textarea
              className="eq-textarea"
              placeholder={t('Instrução / prompt para a IA analisar…', 'Instruction / prompt for the AI to run…')}
              value={rtPrompt}
              onChange={(e) => setRtPrompt(e.target.value)}
              required
            />
          )}

          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
            <button type="button" className="eq-btn soft" onClick={() => setRoutineModalOpen(false)}>
              {t('Cancelar', 'Cancel')}
            </button>
            <button type="submit" className="eq-btn primary" disabled={savingRoutine}>
              <Check size={12} aria-hidden="true" />{' '}
              {savingRoutine
                ? t('Salvando…', 'Saving…')
                : editingTaskId
                  ? t(`Salvar alterações (${platformSubmitShortcut()})`, `Save changes (${platformSubmitShortcut()})`)
                  : t(`Criar rotina (${platformSubmitShortcut()})`, `Create routine (${platformSubmitShortcut()})`)}
            </button>
          </div>
        </form>
      </Overlay>

      {/* Cycle 3: Visible Copy Fallback Modal */}
      <Overlay
        open={Boolean(copyFallback)}
        onClose={() => setCopyFallback(null)}
        variant="modal"
        ariaLabel={copyFallback?.title || t('Copiar texto', 'Copy text')}
        style={{ maxWidth: 540 }}
      >
        {copyFallback && (
          <>
            <div className="st-drawer-head">
              <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                <Copy size={14} aria-hidden="true" />
                <h3 className="st-drawer-title">{copyFallback.title}</h3>
              </div>
              <button
                type="button"
                className="st-icon-btn"
                aria-label={t('Fechar', 'Close')}
                onClick={() => setCopyFallback(null)}
              >
                <X size={14} />
              </button>
            </div>
            <div style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 10 }}>
              <p style={{ margin: 0, fontSize: 12.5, color: 'var(--eq-ink-2)' }}>
                {t(
                  `O navegador bloqueou a cópia automática. Pressione ${platformCopyShortcut()} para copiar:`,
                  `Your browser blocked automatic clipboard copy. Press ${platformCopyShortcut()} to copy:`
                )}
              </p>
              <textarea
                ref={copyFallbackRef}
                data-autofocus
                readOnly
                className="eq-textarea mono"
                style={{ minHeight: 160, fontSize: 12 }}
                value={copyFallback.text}
                onFocus={(e) => e.currentTarget.select()}
              />
              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                <button
                  type="button"
                  className="eq-btn soft sm"
                  onClick={() => {
                    copyFallbackRef.current?.focus();
                    copyFallbackRef.current?.select();
                  }}
                >
                  {t('Selecionar tudo', 'Select all')}
                </button>
                <button
                  type="button"
                  className="eq-btn primary sm"
                  onClick={async () => {
                    try {
                      await navigator.clipboard.writeText(copyFallback.text);
                      onToast(t('Copiado!', 'Copied!'));
                      setCopyFallback(null);
                    } catch {
                      copyFallbackRef.current?.focus();
                      copyFallbackRef.current?.select();
                      onToast(
                        t(
                          `Use ${platformCopyShortcut()} para copiar o texto selecionado.`,
                          `Press ${platformCopyShortcut()} to copy the selected text.`
                        )
                      );
                    }
                  }}
                >
                  <Copy size={12} aria-hidden="true" /> {t('Tentar copiar novamente', 'Try copy again')}
                </button>
              </div>
            </div>
          </>
        )}
      </Overlay>
    </div>
  );
}
