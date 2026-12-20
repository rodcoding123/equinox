import { useEffect, useMemo, useRef, useState } from 'react';
import { Overlay } from './Overlay';
import {
  Check,
  CheckCircle2,
  Cloud,
  Copy,
  Download,
  Eye,
  EyeOff,
  FlaskConical,
  Play,
  Plus,
  Scale,
  SlidersHorizontal,
  Sparkles,
  Square,
  Trash2,
  Trophy,
  Wand2,
  X,
  XCircle,
  Zap,
} from 'lucide-react';
import {
  api,
  ArenaOverview,
  ArenaProgressState,
  ArenaRunResult,
  ArenaTask,
  ArenaTaskOutcome,
  CatalogResponse,
  fmtTime,
} from '../api';
import {
  applyArenaRunLedger,
  fetchCached,
  getCached,
  invalidateCachedPrefix,
  isStaleError,
  patchCachedSilent,
  recordArenaRunMutation,
} from '../cache';
import {
  addArenaCloudSelection,
  arenaModelHistoryKey,
  ArenaSelectionState,
  buildArenaRunPayload,
  computeArenaBlindDuelPairTally,
  computeArenaBlindTally,
  createArenaSelectionState,
  formatInstallJobFeedback,
  isArenaLocalModelActive,
  isArenaResultAllErrors,
  isArenaResultCloud,
  mergeArenaOverviewRuns,
  mergeArenaRunUpdate,
  mergeSingleArenaRun,
  reconcileArenaOverviewSelection,
  resolveArenaBlindVoteMatchesTarget,
  resolveArenaJudgeEntry,
  resolveArenaModelEndpoint,
  resolveNormalizedArenaBlindVote,
  selectDistinctBlindDuelPair,
  setArenaLocalSelection,
  toggleArenaCloudSelection,
  toggleArenaLocalSelection,
} from '../selectors';
import { useLocale } from '../i18n';

interface Props {
  onRefresh: () => void;
  onToast: (msg: string) => void;
}

const ROLE_OPTIONS = [
  { id: 'fullstack', pt: 'Full-Stack Dev', en: 'Full-Stack Dev' },
  { id: 'backend', pt: 'Backend / APIs', en: 'Backend / APIs' },
  { id: 'mobile', pt: 'Mobile (iOS/Android/Flutter)', en: 'Mobile (iOS/Android/Flutter)' },
  { id: 'data', pt: 'Dados / SQL / IA', en: 'Data / SQL / AI' },
  { id: 'devops', pt: 'DevOps / Infra', en: 'DevOps / Infra' },
  { id: 'product_writing', pt: 'Produto / Escrita / Negócios', en: 'Product / Writing / Business' },
];

const STACK_OPTIONS = [
  { id: 'typescript', pt: 'TypeScript / React / Next / Node', en: 'TypeScript / React / Next / Node' },
  { id: 'rust', pt: 'Rust / Systems', en: 'Rust / Systems' },
  { id: 'python', pt: 'Python / FastAPI / ML', en: 'Python / FastAPI / ML' },
  { id: 'go', pt: 'Go / Cloud', en: 'Go / Cloud' },
  { id: 'php', pt: 'PHP / Laravel', en: 'PHP / Laravel' },
  { id: 'java', pt: 'Java / Kotlin / Spring', en: 'Java / Kotlin / Spring' },
  { id: 'csharp', pt: 'C# / .NET', en: 'C# / .NET' },
  { id: 'flutter', pt: 'Flutter / Dart', en: 'Flutter / Dart' },
  { id: 'swift', pt: 'Swift / iOS', en: 'Swift / iOS' },
  { id: 'sql', pt: 'SQL / PostgreSQL / Supabase', en: 'SQL / PostgreSQL / Supabase' },
  { id: 'general', pt: 'Geral / Escrita / Estratégia', en: 'General / Writing / Strategy' },
];

function architectLabel(k: string, en: boolean): string {
  if (k === 'claude') return 'Claude';
  if (k === 'codex') return 'Codex';
  if (k === 'gemini') return 'Antigravity';
  if (k === 'local') return en ? 'Local GPU ($0)' : 'GPU Local ($0)';
  return k;
}

function scoreTone(score: number): 'green' | 'amber' | 'red' {
  if (score >= 78) return 'green';
  if (score >= 52) return 'amber';
  return 'red';
}

function isCloudModelId(id?: string | null): boolean {
  if (!id) return false;
  const l = id.trim().toLowerCase();
  return l.startsWith('claude/') || l.startsWith('codex/') || l.startsWith('gemini/');
}

function cloudProviderBadge(kind?: string, en = false): { label: string; tone: 'green' | 'blue' | 'amber' | 'gray' } {
  const k = (kind || 'local').toLowerCase();
  if (k === 'claude') return { label: 'Claude', tone: 'amber' };
  if (k === 'codex') return { label: 'Codex', tone: 'blue' };
  if (k === 'gemini') return { label: 'Antigravity', tone: 'blue' };
  return { label: en ? 'Local GPU · $0' : 'GPU Local · $0', tone: 'green' };
}

function fmtBenchUsd(v?: number, en = false): string {
  if (!v || v <= 0) return '$0';
  const sym = en ? '$' : 'US$ ';
  if (v < 0.01) return `${sym}${v.toFixed(4)}`;
  return `${sym}${v.toFixed(3)}`;
}

function verifierLabel(v?: string, en = false): { text: string; tone: 'green' | 'blue' | 'amber' | 'gray' } | null {
  if (!v) return null;
  switch (v) {
    case 'aider_patch+node_exec':
      return { text: 'Aider Patch + Node.js', tone: 'green' };
    case 'node_exec':
      return { text: 'Node.js Sandbox', tone: 'green' };
    case 'mutation_test':
      return { text: en ? 'Mutation (4 bugs)' : 'Mutação (4 bugs)', tone: 'green' };
    case 'bfcl_schema':
      return { text: en ? 'Strict BFCL Schema' : 'BFCL Schema Estrito', tone: 'blue' };
    case 'ifeval_strict':
      return { text: en ? 'Strict IFEval' : 'IFEval Estrito', tone: 'blue' };
    case 'aider_patch':
      return { text: 'Aider Patch', tone: 'amber' };
    case 'json_parse':
      return { text: 'JSON Parse', tone: 'blue' };
    default:
      return { text: en ? 'Static Rubric' : 'Rubrica Estática', tone: 'gray' };
  }
}

function curatedBadge(curatedBy: string | undefined, tr: (pt: string, en: string) => string): { label: string; tone: 'blue' | 'green' | 'amber' | 'gray' } | null {
  const c = (curatedBy || '').trim().toLowerCase();
  if (!c || c === 'builtin') return null;
  if (c === 'claude') return { label: tr('Curado: Claude', 'Curated: Claude'), tone: 'blue' };
  if (c === 'codex') return { label: tr('Curado: Codex', 'Curated: Codex'), tone: 'blue' };
  if (c === 'gemini' || c === 'antigravity') return { label: tr('Curado: Gemini', 'Curated: Gemini'), tone: 'blue' };
  if (c === 'local') return { label: tr('Curado: GPU Local', 'Curated: Local GPU'), tone: 'green' };
  if (c === 'repo_dna') return { label: tr('DNA do Repo', 'Repo DNA'), tone: 'green' };
  if (c === 'prompt_replay' || c === 'replay') return { label: tr('Replay real', 'Real replay'), tone: 'amber' };
  if (c === 'profile' || c === 'onboarding') return { label: tr('Perfil', 'Profile'), tone: 'gray' };
  if (c === 'user') return { label: 'Custom', tone: 'gray' };
  return { label: tr(`Curado: ${c}`, `Curated: ${c}`), tone: 'blue' };
}

/** Deterministic unbiased A/B flip per (run_id, task_id) so Model A isn't always the same model. */
function isFlippedPair(runId: string, taskId: string): boolean {
  let h = 2166136261;
  const s = `${runId}:${taskId}`;
  for (let i = 0; i < s.length; i++) {
    h ^= s.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  return (h & 1) === 1;
}

export function ArenaPanel({ onRefresh, onToast }: Props) {
  const { t: tr, tn, locale } = useLocale();
  const isEn = locale === 'en';
  const isEnRef = useRef(isEn);
  useEffect(() => {
    isEnRef.current = isEn;
  }, [isEn]);
  const pickEn = (pt: string | null | undefined, en: string | null | undefined, useEn = isEn) =>
    useEn && en && en.trim().length > 0 ? en : pt || '';
  const [data, setData] = useState<ArenaOverview | null>(() => getCached('arena'));
  const [loadError, setLoadError] = useState<string | null>(null);
  const arenaLoadSeqRef = useRef(0);
  const [selectedSuite, setSelectedSuite] = useState<string>('harness_pro');
  // C10-H03 + C11-M07: Endpoint-bound Arena selection state separating local vs cloud targets,
  // clearing local selections on gateway switches, and preserving intentional empty local selections!
  const [arenaSel, setArenaSel] = useState<ArenaSelectionState>(() =>
    createArenaSelectionState(getCached<ArenaOverview>('arena'))
  );
  const selectedLocalModels = arenaSel.localModels;
  const selectedCloudModels = arenaSel.cloudModels;
  const [legacyActivateConfirm, setLegacyActivateConfirm] = useState<{ model: string } | null>(null);
  const [progress, setProgress] = useState<ArenaProgressState>(
    () =>
      getCached<ArenaOverview>('arena')?.progress ?? {
        running: false,
        run_id: null,
        suite: 'harness_pro',
        current_model: null,
        current_task_title: null,
        completed_steps: 0,
        total_steps: 0,
        percent: 0,
        status_pt: '',
        last_tps: null,
      }
  );
  const [activeRunId, setActiveRunId] = useState<string | null>(null);
  const [inspectedCell, setInspectedCell] = useState<{
    targetKey: string;
    model: string;
    providerLabel: string;
    outcome: ArenaTaskOutcome;
  } | null>(null);
  const [busy, setBusy] = useState<string | null>(null);

  // Blind A/B Duel state
  const [blindMode, setBlindMode] = useState(false);
  const [blindReveal, setBlindReveal] = useState(false);

  // Incremental reuse toggle (default ON: only run untested models on this suite!)
  const [skipTested, setSkipTested] = useState(true);
  const [expandedHistoryModel, setExpandedHistoryModel] = useState<string | null>(null);
  const [customCloudInput, setCustomCloudInput] = useState('');

  // Cross-Provider Judge picker bar
  const [judgePickerOpen, setJudgePickerOpen] = useState(false);

  // Day-0 Profile / Repo DNA / Prompt Replay Modal (hidden at rest)
  const [profileOpen, setProfileOpen] = useState(false);
  const [pRole, setPRole] = useState(() => {
    const r = getCached<CatalogResponse>('models:for_you')?.profile?.effective_role;
    return r === 'data_ai' ? 'data' : r && r !== 'gamedev' ? r : 'fullstack';
  });
  const [pStack, setPStack] = useState('typescript');
  const [pLang, setPLang] = useState(() => {
    const l = getCached<CatalogResponse>('models:for_you')?.profile?.effective_language;
    return l === 'en' ? 'en' : 'pt';
  });
  const [pRepoPath, setPRepoPath] = useState('');
  const pRepoTouchedRef = useRef(false);
  const [pIncludeReplay, setPIncludeReplay] = useState(true);

  // Frontier Co-Design Modal (Claude / Codex / Gemini / Local + Copy MCP prompt)
  const [coDesignOpen, setCoDesignOpen] = useState(false);
  const [coArchitect, setCoArchitect] = useState(() => {
    const cached = getCached<ArenaOverview>('arena')?.available_architects ?? [];
    if (cached.includes('local')) return 'local';
    return cached[0] ?? '';
  });
  const coArchitectTouchedRef = useRef(false);
  const [coRepoPath, setCoRepoPath] = useState('');
  const coRepoTouchedRef = useRef(false);
  const [coFocusNote, setCoFocusNote] = useState('');
  const [coLang, setCoLang] = useState('pt');
  const [mcpCopied, setMcpCopied] = useState(false);

  // New Task Modal state (cleanly hidden at rest!)
  const [newTaskOpen, setNewTaskOpen] = useState(false);
  const [tTitle, setTTitle] = useState('');
  const [tCategory, setTCategory] = useState('coding');
  const [tPrompt, setTPrompt] = useState('');
  const [tMustContain, setTMustContain] = useState('');
  const [tMustNotContain, setTMustNotContain] = useState('Thinking Process:, TODO');
  const [tRequireJson, setTRequireJson] = useState(false);
  const [tMaxWords, setTMaxWords] = useState<string>('140');
  const [tWeight, setTWeight] = useState<number>(2);

  async function loadArena(force = false) {
    const reqSeq = ++arenaLoadSeqRef.current;
    setLoadError(null);
    try {
      const ov = await fetchCached('arena', () => api.arenaOverview(), {
        maxAgeMs: 25_000,
        force,
        // C14-M01 + C15-M01: Apply durable mutation ledger + existing cache so delayed rev-0
        // overviews AFTER cache invalidation STILL preserve accepted votes & judge verdicts!
        mergeIntoCache: (incoming, existing) => {
          const fromRaw = applyArenaRunLedger(
            incoming,
            (inRun: ArenaRunResult, exRun: ArenaRunResult) => mergeSingleArenaRun(inRun, exRun),
            { pruneFromRaw: true }
          );
          return mergeArenaOverviewRuns(fromRaw, existing);
        },
      });
      if (reqSeq !== arenaLoadSeqRef.current) return;
      const withLedger = applyArenaRunLedger(
        ov,
        (inRun: ArenaRunResult, exRun: ArenaRunResult) => mergeSingleArenaRun(inRun, exRun),
        { pruneFromRaw: false }
      );
      setData((prev) => mergeArenaOverviewRuns(withLedger, prev));
      setProgress(ov.progress);
      setArenaSel((prev) => reconcileArenaOverviewSelection(prev, ov));
      // C13-L02: Functional updater preserves an intentionally selected historical run across SSE refreshes!
      setActiveRunId((curr) =>
        curr && ov.runs.some((r) => r.id === curr) ? curr : ov.runs[0]?.id ?? null
      );
      // C14-H03: Reconcile repo & Co-Design architect via functional updaters so mounted listeners
      // NEVER overwrite explicit user choices (especially `local` -> cloud or repo B -> repo A)!
      const firstRepo = ov.detected_repos?.[0]?.path;
      if (firstRepo) {
        setPRepoPath((curr) => (curr || pRepoTouchedRef.current ? curr : firstRepo));
        setCoRepoPath((curr) => (curr || coRepoTouchedRef.current ? curr : firstRepo));
      }
      if (ov.available_architects?.length > 0) {
        const avail = ov.available_architects;
        setCoArchitect((curr) => {
          if (curr && avail.includes(curr)) return curr;
          // If the user explicitly selected an architect (e.g. `local`) and it disappeared,
          // clear selection and require deliberate re-choice instead of silently switching to cloud!
          if (coArchitectTouchedRef.current) return '';
          return avail.includes('local') ? 'local' : avail[0];
        });
      }
    } catch (err) {
      if (isStaleError(err)) return;
      const msg = err instanceof Error ? err.message : tr('Erro ao carregar Arena local.', 'Failed to load local Arena.');
      setLoadError(msg);
      onToast(msg);
    }
  }

  useEffect(() => {
    loadArena(false);
  }, []);

  // Listen to dedicated real-time Arena SSE events & setup completions from App.tsx (zero global re-render!)
  useEffect(() => {
    const onArenaEvent = (ev: Event) => {
      const detail = (ev as CustomEvent<{ type?: string; data?: unknown }>).detail;
      if (!detail) return;
      if (detail.type === 'arena_progress' && detail.data) {
        setProgress(detail.data as ArenaProgressState);
      } else if (detail.type === 'arena_finished' && detail.data) {
        const finished = detail.data as ArenaRunResult;
        const finishedSummary =
          isEnRef.current && finished.summary_en ? finished.summary_en : finished.summary_pt;
        setProgress((p) => ({
          ...p,
          running: false,
          percent: 100,
          status_pt: finished.summary_pt,
          status_en: finished.summary_en ?? finished.summary_pt,
        }));
        setActiveRunId(finished.id);
        setInspectedCell(null);
        // C12-M12: App.tsx owns `invalidateCachedPrefix('arena')` BEFORE dispatching `equinox:arena`.
        loadArena(true);
        onToast(finishedSummary);
      } else if (detail.type === 'arena_updated') {
        loadArena(true);
      }
    };
    // C13-M12 + C15-M05: Keep mounted Arena synchronized when setup or catalog changes active model or gateway!
    const onSetupDone = () => {
      void loadArena(true);
    };
    window.addEventListener('equinox:arena', onArenaEvent);
    window.addEventListener('equinox:setup-done', onSetupDone);
    window.addEventListener('equinox:arena-refresh', onSetupDone);
    return () => {
      window.removeEventListener('equinox:arena', onArenaEvent);
      window.removeEventListener('equinox:setup-done', onSetupDone);
      window.removeEventListener('equinox:arena-refresh', onSetupDone);
    };
  }, []);

  function toggleLocalModel(m: string) {
    setArenaSel((prev) => toggleArenaLocalSelection(prev, m, data?.ollama_endpoint));
  }

  function toggleCloudModel(m: string) {
    setArenaSel((prev) => toggleArenaCloudSelection(prev, m));
  }

  const totalSelectedCount = selectedLocalModels.length + selectedCloudModels.length;

  async function handleRunArena() {
    if (totalSelectedCount === 0) {
      onToast(tr('Selecione pelo menos 1 modelo local ou nuvem para testar.', 'Select at least 1 local or cloud model to benchmark.'));
      return;
    }
    const effectiveSkip = skipTested && untestedSelected.length > 0;
    setBusy('run');
    setInspectedCell(null);
    setBlindMode(false);
    setBlindReveal(false);
    try {
      // C10-H03 + C10-M06 + C11-M07: Submit explicit typed targets bound strictly to
      // `arenaSel.boundOllamaEndpoint` so selections NEVER migrate across gateways!
      const payload = buildArenaRunPayload(arenaSel, selectedSuite, effectiveSkip);
      const prog = await api.arenaRun(payload);
      setProgress(prog);
      onToast(
        effectiveSkip && reusedSelected.length > 0
          ? tr(
              `Arena incremental iniciada: ${tn(untestedSelected.length, ['novo', 'novos'], ['new', 'new'])} + ${tn(reusedSelected.length, ['reaproveitado', 'reaproveitados'], ['reused', 'reused'])}.`,
              `Incremental Arena started: ${untestedSelected.length} new + ${reusedSelected.length} reused.`
            )
          : tr(
              `Arena iniciada: ${tn(totalSelectedCount, ['modelo', 'modelos'], ['model', 'models'])} sob a carga atual do PC.`,
              `Arena started: ${tn(totalSelectedCount, ['modelo', 'modelos'], ['model', 'models'])} under current system load.`
            )
      );
    } catch (err) {
      onToast(err instanceof Error ? err.message : tr('Erro ao iniciar Arena.', 'Failed to start Arena.'));
    } finally {
      setBusy(null);
    }
  }

  async function handleCancel() {
    try {
      await api.arenaCancel();
      onToast(tr('Cancelando Arena após a tarefa atual…', 'Cancelling Arena after the current task…'));
    } catch {
      // ignore
    }
  }

  async function handleGenerateProfileSuite(e: React.FormEvent) {
    e.preventDefault();
    setBusy('profile');
    try {
      const r = await api.arenaProfileSuite({
        role: pRole,
        stack: pStack,
        language: pLang,
        repo_path: pRepoPath.trim() ? pRepoPath : null,
        include_replay: pIncludeReplay,
      });
      setProfileOpen(false);
      setSelectedSuite('personal');
      invalidateCachedPrefix('arena');
      await loadArena(true);
      onToast(r.message);
    } catch (err) {
      onToast(err instanceof Error ? err.message : tr('Erro ao personalizar suite.', 'Failed to customize suite.'));
    } finally {
      setBusy(null);
    }
  }

  async function handleCoDesignSubmit(e: React.FormEvent) {
    e.preventDefault();
    if (!coArchitect || !architects.includes(coArchitect)) {
      onToast(tr('Selecione um arquiteto disponível antes de continuar.', 'Select an available architect before continuing.'));
      return;
    }
    setBusy(`codesign_${coArchitect}`);
    try {
      const r = await api.arenaCoDesign({
        architect: coArchitect,
        repo_path: coRepoPath.trim() ? coRepoPath : null,
        omit_repo: coRepoTouchedRef.current && !coRepoPath.trim(),
        focus_note: coFocusNote.trim() ? coFocusNote.trim() : null,
        language: coLang,
      });
      setCoDesignOpen(false);
      setSelectedSuite('personal');
      invalidateCachedPrefix('arena');
      await loadArena(true);
      onToast(r.message);
    } catch (err) {
      onToast(err instanceof Error ? err.message : tr('Erro na co-criação com IA.', 'AI co-design failed.'));
    } finally {
      setBusy(null);
    }
  }

  async function handleCopyMcpPrompt() {
    const repoHint = coRepoPath.trim() ? ` (repo: ${coRepoPath})` : '';
    const focusHint = coFocusNote.trim()
      ? tr(` Foco extra: ${coFocusNote.trim()}.`, ` Extra focus: ${coFocusNote.trim()}.`)
      : '';
    const prompt = tr(
      `Usando o que você já sabe sobre meu projeto${repoHint}, meu estilo de código e as tarefas que fizemos juntos, chame a tool MCP \`equinox_arena_curate\` para criar 5 desafios realistas e verificáveis na minha Arena local (suite="personal") e em seguida rode \`equinox_arena_run(suite="personal", wait=true)\` para comparar meus modelos locais na GPU e me recomendar o melhor.${focusHint}`,
      `Using what you already know about my project${repoHint}, coding style, and recent tasks, call the MCP tool \`equinox_arena_curate\` to create 5 realistic, verifiable challenges in my local Arena (suite="personal"), then run \`equinox_arena_run(suite="personal", wait=true)\` to compare my local GPU models and recommend the best one.${focusHint}`
    );
    try {
      await navigator.clipboard.writeText(prompt);
      setMcpCopied(true);
      onToast(
        tr(
          'Prompt MCP copiado! Cole no seu chat ativo do Claude, Codex ou Antigravity.',
          'MCP prompt copied! Paste it into your active Claude, Codex, or Antigravity chat.'
        )
      );
      setTimeout(() => setMcpCopied(false), 2600);
    } catch {
      onToast(tr('Não foi possível copiar para a área de transferência.', 'Could not copy to clipboard.'));
    }
  }

  async function handleJudgeRun(provider: string) {
    if (!activeRun) return;
    setBusy(`judge_${provider}`);
    try {
      const updated = await api.arenaJudgeRun(activeRun.id, provider);
      setJudgePickerOpen(false);
      // C13-M02 + C13-M03 + C14-M01 + C15-M01: Record in durable mutation ledger (survives cache
      // invalidation!), update React state, AND silently patch cache without bumping epochs!
      recordArenaRunMutation(updated, (ex, inc) => mergeSingleArenaRun(inc, ex));
      setData((prev) => mergeArenaRunUpdate(prev, updated));
      patchCachedSilent<ArenaOverview>('arena', (prev) => mergeArenaRunUpdate(prev, updated));
      onToast(
        tr(
          `Avaliação semântica concluída por ${architectLabel(provider, isEn)}!`,
          `Semantic evaluation finished by ${architectLabel(provider, isEn)}!`
        )
      );
    } catch (err) {
      onToast(err instanceof Error ? err.message : tr('Erro ao executar Juiz IA.', 'Failed to run AI Judge.'));
    } finally {
      setBusy(null);
    }
  }

  async function handleBlindVote(taskId: string, winnerModel: string) {
    if (!activeRun) return;
    setBusy(`vote_${taskId}`);
    try {
      const updated = await api.arenaBlindVote(activeRun.id, taskId, winnerModel);
      // C13-M02 + C13-M03 + C14-M01 + C15-M01: Record in durable mutation ledger + update state & cache!
      recordArenaRunMutation(updated, (ex, inc) => mergeSingleArenaRun(inc, ex));
      setData((prev) => mergeArenaRunUpdate(prev, updated));
      patchCachedSilent<ArenaOverview>('arena', (prev) => mergeArenaRunUpdate(prev, updated));
    } catch (err) {
      onToast(err instanceof Error ? err.message : tr('Erro ao registrar voto cego.', 'Failed to record blind vote.'));
    } finally {
      setBusy(null);
    }
  }

  async function handleInstallRival(modelId: string, name: string, targetEndpoint?: string) {
    setBusy(`rival_${modelId}`);
    try {
      const endpoint = targetEndpoint || data?.ollama_endpoint || undefined;
      const res = await api.setupInstallModel(modelId, { backend: 'ollama', endpoint });
      invalidateCachedPrefix('setup:');
      invalidateCachedPrefix('models:');
      invalidateCachedPrefix('arena');
      // C14-M05: Immediately schedule replacement Arena fetch so invalidating never strands mounted Arena!
      void loadArena(true);
      const fb =
        res.state === 'running'
          ? tr(
              `Baixando rival ${name} em segundo plano — acompanhe na barra superior!`,
              `Downloading rival ${name} in the background — track progress in the top bar!`
            )
          : formatInstallJobFeedback(res, locale, name, 'ollama');
      if (fb) onToast(fb);
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : tr('Erro ao iniciar download do rival.', 'Failed to start rival download.'));
    } finally {
      setBusy(null);
    }
  }

  async function handleCreateTask(e: React.FormEvent) {
    e.preventDefault();
    if (!tTitle.trim() || !tPrompt.trim()) return;
    setBusy('create_task');
    try {
      const splitCsv = (s: string) =>
        s
          .split(',')
          .map((x) => x.trim())
          .filter(Boolean);
      const targetSuite =
        selectedSuite === 'personal' || selectedSuite === 'custom' ? selectedSuite : 'custom';
      await api.arenaUpsertTask({
        suite: targetSuite,
        title: tTitle.trim(),
        category: tCategory,
        prompt: tPrompt.trim(),
        must_contain: splitCsv(tMustContain),
        must_not_contain: splitCsv(tMustNotContain),
        require_json: tRequireJson,
        max_words: tMaxWords.trim() ? Math.max(10, Number(tMaxWords) || 120) : null,
        weight: tWeight,
        enabled: true,
        curated_by: 'user',
      });
      setTTitle('');
      setTPrompt('');
      setTMustContain('');
      setNewTaskOpen(false);
      setSelectedSuite(targetSuite);
      invalidateCachedPrefix('arena');
      await loadArena(true);
      onToast(tr('Tarefa customizada salva na sua Arena!', 'Custom task saved to your Arena!'));
    } catch (err) {
      onToast(err instanceof Error ? err.message : tr('Erro ao salvar tarefa.', 'Failed to save task.'));
    } finally {
      setBusy(null);
    }
  }

  async function handleToggleTask(task: ArenaTask) {
    try {
      const updated = await api.arenaUpsertTask({
        id: task.id,
        suite: task.suite,
        title: task.title,
        category: task.category,
        prompt: task.prompt,
        must_contain: task.must_contain,
        must_not_contain: task.must_not_contain,
        require_json: task.require_json,
        max_words: task.max_words,
        weight: task.weight,
        enabled: !task.enabled,
        curated_by: task.curated_by,
      });
      // C15-M01: Functional updater + silent cache patch so a pending task toggle NEVER reverts
      // concurrent blind votes or judge verdicts from a stale closure snapshot!
      setData((prev) =>
        prev
          ? {
              ...prev,
              tasks: prev.tasks.map((x) => (x.id === task.id ? updated : x)),
            }
          : prev
      );
      patchCachedSilent<ArenaOverview>('arena', (prev) =>
        prev
          ? {
              ...prev,
              tasks: prev.tasks.map((x) => (x.id === task.id ? updated : x)),
            }
          : prev
      );
      invalidateCachedPrefix('arena');
      await loadArena(true);
    } catch (err) {
      onToast(err instanceof Error ? err.message : tr('Erro ao atualizar tarefa.', 'Failed to update task.'));
    }
  }

  async function handleDeleteTask(id: string) {
    try {
      await api.arenaDeleteTask(id);
      invalidateCachedPrefix('arena');
      await loadArena(true);
      onToast(tr('Tarefa removida.', 'Task deleted.'));
    } catch (err) {
      onToast(err instanceof Error ? err.message : tr('Erro ao remover tarefa.', 'Failed to delete task.'));
    }
  }

  async function handleActivateWinner(
    model: string,
    endpointBase?: string | null,
    originInferredLegacy?: boolean,
    explicitEndpointOverride?: string,
    busyKey?: string
  ) {
    // F-H02 + C10-M06 + C11-M10: Resolve strictly from recorded run/model provenance (NEVER
    // silently falling back to a custom current overview gateway OR fabricating provenance for
    // reused unknown-origin legacy records!).
    const endpoint =
      explicitEndpointOverride ||
      resolveArenaModelEndpoint(endpointBase, activeRun?.ollama_base, originInferredLegacy);
    if (!endpoint) {
      setLegacyActivateConfirm({ model });
      return;
    }
    setLegacyActivateConfirm(null);
    setBusy(busyKey || `act_${model}`);
    try {
      const res = await api.setupInstallModel(model, { backend: 'ollama', endpoint });
      invalidateCachedPrefix('models:');
      invalidateCachedPrefix('setup:');
      invalidateCachedPrefix('arena');
      void loadArena(true);
      const fb = formatInstallJobFeedback(res, locale, model, 'ollama');
      if (fb) onToast(fb);
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : tr('Erro ao ativar modelo.', 'Failed to activate model.'));
    } finally {
      setBusy(null);
    }
  }

  const installedModels = data?.installed_models ?? [];
  const architects = data?.available_architects?.length ? data.available_architects : ['local'];
  const detectedRepos = data?.detected_repos ?? [];
  const suggestedRivals = data?.suggested_rivals ?? [];
  const suiteTasks = (data?.tasks ?? []).filter((t) => t.suite === selectedSuite);
  const runs = data?.runs ?? [];
  const activeRun: ArenaRunResult | null =
    runs.find((r) => r.id === activeRunId) ?? runs[0] ?? null;

  const testedTargetSet = useMemo(() => {
    const typed = data?.tested_targets_by_suite?.[selectedSuite];
    if (typed && typed.length > 0) {
      return new Set(typed.map((k) => k.toLowerCase()));
    }
    const legacy = data?.tested_by_suite?.[selectedSuite] ?? [];
    const s = new Set<string>();
    for (const m of legacy) {
      s.add(`local:${m.toLowerCase()}`);
      s.add(`cloud:${m.toLowerCase()}`);
    }
    return s;
  }, [data, selectedSuite]);

  const selectedTypedKeys = useMemo(
    () => [
      ...selectedLocalModels.map((m) => `local:${m.toLowerCase()}`),
      ...selectedCloudModels.map((m) => `cloud:${m.toLowerCase()}`),
    ],
    [selectedLocalModels, selectedCloudModels]
  );

  const untestedSelected = useMemo(
    () => selectedTypedKeys.filter((k) => !testedTargetSet.has(k)),
    [selectedTypedKeys, testedTargetSet]
  );
  const reusedSelected = useMemo(
    () => selectedTypedKeys.filter((k) => testedTargetSet.has(k)),
    [selectedTypedKeys, testedTargetSet]
  );

  // C10-M06: Per-(kind, canonical endpoint, model) multi-run history on activeRun.suite (only fresh runs)
  const historyByModel = useMemo(() => {
    const map: Record<
      string,
      Array<{
        runId: string;
        at: string;
        score: number;
        tps: number;
        latency: number;
        loadLabel: string;
        loadLevel: string;
      }>
    > = {};
    if (!activeRun) return map;
    for (const r of runs) {
      if (r.suite !== activeRun.suite || r.cancelled) continue;
      for (const mr of r.results) {
        if (mr.reused_from_run_id) continue;
        const ctx = mr.system_context ?? r.system_context ?? null;
        const entry = {
          runId: r.id,
          at: mr.tested_at || r.created_at,
          score: mr.overall_score,
          tps: mr.speed_avg_tps,
          latency: mr.avg_latency_secs,
          loadLabel:
            pickEn(ctx?.label_pt, ctx?.label_en) ||
            tr('Sem telemetria de carga', 'No load telemetry'),
          loadLevel: ctx?.load_level || 'calm',
        };
        const hKey = arenaModelHistoryKey(mr, r.ollama_base);
        const arr = (map[hKey] = map[hKey] || []);
        if (!arr.some((x) => x.runId === r.id)) {
          arr.push(entry);
        }
      }
    }
    return map;
  }, [runs, activeRun]);

  const loadTone = (lvl?: string): 'green' | 'amber' | 'red' | 'gray' => {
    if (lvl === 'calm') return 'green';
    if (lvl === 'moderate') return 'amber';
    if (lvl === 'heavy') return 'red';
    return 'gray';
  };

  // C11-M08 + C17-M04 + C17-L04: Typed Blind A/B summary tally & distinct canonical competitor pair!
  const blindTally = useMemo(() => computeArenaBlindTally(activeRun), [activeRun]);
  const duelPair = useMemo(() => selectDistinctBlindDuelPair(activeRun), [activeRun]);
  const canBlindDuel = duelPair !== null;
  const effectiveBlindMode = blindMode && canBlindDuel;

  useEffect(() => {
    if (!canBlindDuel && blindMode) {
      setBlindMode(false);
      setBlindReveal(false);
    }
  }, [canBlindDuel, blindMode]);

  // P1-10: Complete pre-hydration loading & error states so Benchmark NEVER flashes 0 tasks / No custom tasks yet!
  if (!data) {
    if (loadError) {
      return (
        <div className="st-panel" style={{ padding: 24, display: 'flex', flexDirection: 'column', alignItems: 'center', gap: 10 }}>
          <div style={{ fontSize: 13.5, fontWeight: 600 }}>
            {tr('Não foi possível carregar o Benchmark local.', 'Could not load Local Benchmark.')}
          </div>
          <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>{loadError}</div>
          <button type="button" className="eq-btn soft sm" onClick={() => loadArena(true)}>
            {tr('Tentar de novo', 'Retry')}
          </button>
        </div>
      );
    }
    return (
      <div className="st-panel" style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 12 }} aria-busy="true">
        <div className="eq-skeleton" style={{ height: 22, width: '44%' }} />
        <div className="eq-skeleton" style={{ height: 48, width: '100%' }} />
        <div className="eq-skeleton" style={{ height: 110, width: '100%' }} />
      </div>
    );
  }

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
      {/* 1. 1-Click Benchmark Launcher Card */}
      <div className="st-panel">
        <div className="st-row" style={{ alignItems: 'flex-start', gap: 12, flexWrap: 'wrap' }}>
          <div style={{ flex: 1, minWidth: 230 }}>
            <div className="st-row-title" style={{ display: 'flex', alignItems: 'center', gap: 7, flexWrap: 'wrap' }}>
              <FlaskConical size={14} />
              <span>{tr('Arena Local — Benchmark Customizado ($0)', 'Local Arena — Custom Benchmark ($0)')}</span>
              {data?.current_system_context && (
                <span
                  className={`eq-pill ${loadTone(data.current_system_context.load_level)}`}
                  style={{ fontSize: 11, fontWeight: 500 }}
                  title={tr('Carga real do seu sistema agora (gravada em cada modelo testado)', 'Current system load (recorded with each tested model)')}
                >
                  {pickEn(
                    data.current_system_context.label_pt,
                    data.current_system_context.label_en
                  )}
                </span>
              )}
            </div>
            <div className="st-row-sub" style={{ marginTop: 2 }}>
              {tr(
                'Duelo justo na sua GPU usando o DNA real do seu repositório, replay das suas tarefas ou co-criado com seu Claude, Codex e Antigravity.',
                'Fair head-to-head on your GPU using your real repo DNA, task replay, or challenges co-designed with Claude, Codex, and Antigravity.'
              )}
            </div>
          </div>

          <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
            <button
              className="eq-btn soft sm"
              disabled={progress.running}
              onClick={() => setProfileOpen(true)}
              title={tr('Wizard de 10s: escolhe seu perfil, stack, repositório real e replay de tarefas', '10-second wizard: pick your role, stack, real repo, and task replay')}
            >
              <SlidersHorizontal size={12} /> {tr('Personalizar', 'Customize')}
            </button>
            <button
              className="eq-btn soft sm"
              disabled={progress.running}
              onClick={() => setCoDesignOpen(true)}
              title={tr('Peça ao Claude, Codex, Antigravity ou GPU Local para desenhar 5 desafios sob medida', 'Ask Claude, Codex, Antigravity, or Local GPU to design 5 tailored challenges')}
            >
              <Wand2 size={12} /> {tr('Co-criar com IA', 'Co-design with AI')}
            </button>
            <button
              className="eq-btn soft sm"
              disabled={progress.running}
              onClick={() => setNewTaskOpen(true)}
            >
              <Plus size={12} /> {tr('Nova tarefa', 'New task')}
            </button>
            {progress.running ? (
              <button className="eq-btn soft sm" style={{ color: 'var(--eq-red)' }} onClick={handleCancel}>
                <Square size={11} /> {tr('Cancelar', 'Cancel')}
              </button>
            ) : (
              <button
                className="eq-btn primary sm"
                disabled={busy === 'run' || totalSelectedCount === 0}
                onClick={handleRunArena}
                title={
                  skipTested && untestedSelected.length > 0 && reusedSelected.length > 0
                    ? tr(
                        `Testa só os ${untestedSelected.length} novos e junta os ${reusedSelected.length} já testados no mesmo pódio`,
                        `Tests only the ${untestedSelected.length} new models and combines them with ${reusedSelected.length} already-tested models`
                      )
                    : skipTested && untestedSelected.length === 0
                      ? tr('Todos os selecionados já foram testados nesta suite — clique para re-testar', 'All selected models were already tested on this suite — click to re-run')
                      : tr('Testa todos os modelos selecionados sob a carga atual do PC', 'Benchmark all selected models under current system load')
                }
              >
                <Play size={12} />{' '}
                {skipTested && untestedSelected.length > 0 && reusedSelected.length > 0
                  ? tr(`Rodar novos (${untestedSelected.length})`, `Run new (${untestedSelected.length})`)
                  : skipTested && untestedSelected.length === 0 && totalSelectedCount > 0
                    ? tr(`Re-testar (${totalSelectedCount})`, `Re-test (${totalSelectedCount})`)
                    : tr(`Rodar Arena (${totalSelectedCount})`, `Run Arena (${totalSelectedCount})`)}
              </button>
            )}
          </div>
        </div>

        {/* Model Selector Chips (Local GPU + Connected Cloud Providers) */}
        <div style={{ padding: '10px 16px', borderTop: '1px solid var(--eq-line)', background: 'var(--eq-canvas)' }}>
          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', marginBottom: 6, gap: 8, flexWrap: 'wrap' }}>
            <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--eq-ink-2)' }}>
              {tr('GPU Local · $0', 'Local GPU · $0')} ({selectedLocalModels.length}/{installedModels.length} ·{' '}
              {tn(totalSelectedCount, ['selecionado', 'selecionados'], ['selected', 'selected'])}
              {reusedSelected.length > 0
                ? tr(
                    ` · ${tn(reusedSelected.length, ['já testado', 'já testados'], ['already tested', 'already tested'])}`,
                    ` · ${reusedSelected.length} already tested`
                  )
                : ''}
              )
            </span>
            <div style={{ display: 'flex', alignItems: 'center', gap: 10 }}>
              <label
                style={{
                  display: 'inline-flex',
                  alignItems: 'center',
                  gap: 5,
                  fontSize: 11,
                  color: 'var(--eq-ink-2)',
                  cursor: 'pointer',
                }}
                title={tr(
                  'Pula modelos (locais ou nuvem) que já têm nota nesta suite exata e os une no mesmo pódio — poupa GPU e cota semanal!',
                  'Skips models that already have a score on this exact suite and combines them on the same podium'
                )}
              >
                <input
                  type="checkbox"
                  checked={skipTested}
                  disabled={progress.running}
                  onChange={(e) => setSkipTested(e.target.checked)}
                />
                {tr('Pular já testados', 'Skip already tested')}
              </label>
              {installedModels.length > 1 && (
                <button
                  className="eq-btn ghost sm"
                  style={{ padding: '1px 6px', fontSize: 11 }}
                  onClick={() => {
                    setArenaSel((prev) =>
                      setArenaLocalSelection(
                        prev,
                        prev.localModels.length === installedModels.length ? [] : [...installedModels],
                        data?.ollama_endpoint
                      )
                    );
                  }}
                >
                  {selectedLocalModels.length === installedModels.length
                    ? tr('Limpar locais', 'Clear local')
                    : tr('Todos locais', 'All local')}
                </button>
              )}
            </div>
          </div>
          {arenaSel.endpointChangedNotice && (
            <div
              style={{
                marginBottom: 8,
                padding: '6px 10px',
                borderRadius: 8,
                fontSize: 11.5,
                background: 'rgba(217, 119, 6, 0.08)',
                border: '1px solid var(--eq-line)',
                color: 'var(--eq-ink-2)',
              }}
            >
              {tr(
                `O servidor Ollama mudou para ${arenaSel.boundOllamaEndpoint || 'outro endereço'}. Selecione novamente os modelos locais que deseja testar neste servidor.`,
                `The Ollama gateway changed to ${arenaSel.boundOllamaEndpoint || 'another endpoint'}. Please reselect the local models to benchmark on this server.`
              )}
            </div>
          )}
          {installedModels.length === 0 ? (
            <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
              {tr(
                'Nenhum modelo local detectado — baixe 1 ou mais na aba Catálogo ou selecione seus provedores na nuvem abaixo.',
                'No local models detected — download one from the Catalog tab or pick your connected cloud providers below.'
              )}
            </div>
          ) : (
            <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
              {installedModels.map((m) => {
                const picked = selectedLocalModels.includes(m);
                const isActive = isArenaLocalModelActive(
                  m,
                  data?.ollama_endpoint,
                  data?.active_model,
                  data?.active_model_endpoint
                );
                const alreadyTested = testedTargetSet.has(`local:${m.toLowerCase()}`);
                return (
                  <button
                    key={`local:${m}`}
                    type="button"
                    disabled={progress.running}
                    className={`eq-btn sm ${picked ? 'primary' : 'soft'}`}
                    style={{ fontSize: 11.5, padding: '4px 10px' }}
                    onClick={() => toggleLocalModel(m)}
                    title={
                      alreadyTested
                        ? tr('Já testado nesta suite', 'Already tested on this suite')
                        : tr('Ainda não testado nesta suite', 'Not yet tested on this suite')
                    }
                  >
                    {picked && <Check size={11} />}
                    <span className="mono">{m}</span>
                    {alreadyTested && <span style={{ opacity: 0.78, fontSize: 11 }}>· ✓</span>}
                    {isActive && <span style={{ opacity: 0.7, fontSize: 11 }}>· {tr('ativo', 'active')}</span>}
                  </button>
                );
              })}
            </div>
          )}

          {/* Connected Cloud Providers (Claude / Codex / Gemini via user's subscription CLIs!) */}
          {(data?.connected_cloud_models?.length ?? 0) > 0 && (
            <div style={{ marginTop: 10, paddingTop: 10, borderTop: '1px dashed var(--eq-line)' }}>
              <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', marginBottom: 6, gap: 8, flexWrap: 'wrap' }}>
                <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--eq-ink-2)', display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                  <Cloud size={12} />
                  {tr('Provedores conectados na nuvem (sua assinatura)', 'Connected cloud providers (your subscriptions)')}
                </span>
                <span style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>
                  {tr('Modo enxuto: sem MCP, sem salvar sessão', 'Lean mode: no MCP overhead, no saved session')}
                </span>
              </div>
              <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap', alignItems: 'center' }}>
                {(data?.connected_cloud_models ?? []).map((cm) => {
                  const picked = selectedCloudModels.includes(cm.id);
                  const alreadyTested = testedTargetSet.has(`cloud:${cm.id.toLowerCase()}`);
                  return (
                    <button
                      key={`cloud:${cm.id}`}
                      type="button"
                      disabled={progress.running || !cm.installed}
                      className={`eq-btn sm ${picked ? 'primary' : 'soft'}`}
                      style={{
                        fontSize: 11.5,
                        padding: '4px 10px',
                        opacity: cm.installed ? 1 : 0.45,
                      }}
                      onClick={() => cm.installed && toggleCloudModel(cm.id)}
                      title={cm.installed ? `${cm.id} — ${cm.note_pt}` : cm.note_pt}
                    >
                      {picked && <Check size={11} />}
                      <span>{cm.display_label}</span>
                      {alreadyTested && <span style={{ opacity: 0.78, fontSize: 11 }}>· ✓</span>}
                      {!cm.installed && <span style={{ opacity: 0.75, fontSize: 11 }}>· {tr('CLI ausente', 'CLI missing')}</span>}
                    </button>
                  );
                })}
                {/* Render any custom cloud targets added by the user */}
                {selectedCloudModels
                  .filter(
                    (id) => !(data?.connected_cloud_models ?? []).some((c) => c.id === id)
                  )
                  .map((customId) => (
                    <button
                      key={`cloud-custom:${customId}`}
                      type="button"
                      disabled={progress.running}
                      className="eq-btn sm primary"
                      style={{ fontSize: 11.5, padding: '4px 10px' }}
                      onClick={() => toggleCloudModel(customId)}
                    >
                      <Check size={11} />
                      <span className="mono">{customId}</span>
                    </button>
                  ))}
                <form
                  onSubmit={(e) => {
                    e.preventDefault();
                    const v = customCloudInput.trim();
                    if (!isCloudModelId(v)) {
                      onToast(tr('Use o formato claude/<modelo>, codex/<modelo>[:low|high] ou gemini/<modelo>.', 'Use the format claude/<model>, codex/<model>[:low|high], or gemini/<model>.'));
                      return;
                    }
                    if (!selectedCloudModels.includes(v)) {
                      setArenaSel((prev) => addArenaCloudSelection(prev, v));
                    }
                    setCustomCloudInput('');
                  }}
                  style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}
                >
                  <input
                    className="eq-input mono"
                    style={{ width: 206, maxWidth: '100%', fontSize: 11, padding: '3px 8px' }}
                    placeholder={tr('+ claude/sonnet, codex/o4-mini', '+ claude/sonnet, codex/o4-mini')}
                    value={customCloudInput}
                    disabled={progress.running}
                    onChange={(e) => setCustomCloudInput(e.target.value)}
                  />
                  {customCloudInput.trim().length > 0 && (
                    <button type="submit" className="eq-btn soft sm" style={{ padding: '3px 7px', fontSize: 11 }}>
                      {tr('Adicionar', 'Add')}
                    </button>
                  )}
                </form>
              </div>
            </div>
          )}

          {/* Day-0 Rival Suggestion Strip when user has <= 1 installed model */}
          {installedModels.length <= 1 && suggestedRivals.length > 0 && (
            <div
              style={{
                marginTop: 10,
                padding: '9px 12px',
                borderRadius: 10,
                border: '1px dashed var(--eq-line-strong)',
                background: 'var(--eq-surface)',
              }}
            >
              <div style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--eq-ink-2)', marginBottom: 6 }}>
                {tr('Baixe 1 rival que cabe 100% na sua GPU para comparar lado a lado:', 'Download 1 rival that fits your GPU to compare side by side:')}
              </div>
              <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                {suggestedRivals.slice(0, 3).map((rv) => (
                  <div
                    key={rv.id}
                    style={{
                      display: 'flex',
                      alignItems: 'center',
                      gap: 8,
                      padding: '5px 10px',
                      borderRadius: 8,
                      border: '1px solid var(--eq-line)',
                      background: 'var(--eq-canvas)',
                      fontSize: 11.5,
                    }}
                  >
                    <div>
                      <div style={{ fontWeight: 600 }}>{rv.name}</div>
                      <div style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>
                        {rv.size_gb.toFixed(1)} GB · {rv.fit_label}
                      </div>
                    </div>
                    <button
                      type="button"
                      className="eq-btn soft sm"
                      style={{ padding: '3px 8px', fontSize: 11 }}
                      disabled={busy === `rival_${rv.id}`}
                      onClick={() => handleInstallRival(rv.id, rv.name, rv.target_endpoint)}
                    >
                      <Download size={11} /> {busy === `rival_${rv.id}` ? tr('Baixando…', 'Downloading…') : tr('Baixar', 'Download')}
                    </button>
                  </div>
                ))}
              </div>
            </div>
          )}
        </div>

        {/* Suite Selector Strip */}
        <div style={{ padding: '10px 16px', borderTop: '1px solid var(--eq-line)' }}>
          <div className="eq-seg" style={{ flexWrap: 'wrap' }}>
            {(data?.suites ?? []).map((s) => (
              <button
                key={s.id}
                disabled={progress.running}
                className={`eq-seg-btn ${selectedSuite === s.id ? 'active' : ''}`}
                onClick={() => setSelectedSuite(s.id)}
              >
                {pickEn(s.label_pt, s.label_en)}{' '}
                <span style={{ opacity: 0.65, fontSize: 11 }}>({s.task_count})</span>
              </button>
            ))}
          </div>
          <div
            style={{
              marginTop: 8,
              display: 'flex',
              alignItems: 'center',
              justifyContent: 'space-between',
              gap: 8,
              flexWrap: 'wrap',
              fontSize: 11,
              color: 'var(--eq-ink-3)',
            }}
          >
            <span>
              <strong>{tr('Régua Unificada Equinox:', 'Unified Equinox Rubric:')}</strong>{' '}
              {tr(
                '50% Corretude Verificada · 25% Formato/Schema · 15% Edge-Cases · 10% Velocidade',
                '50% Verified Correctness · 25% Format/Schema · 15% Edge-Cases · 10% Speed'
              )}
            </span>
            {data?.node_runtime_available ? (
              <span className="eq-pill green" style={{ fontSize: 11, padding: '1px 7px' }}>
                {tr('Execução real Node.js ativa', 'Live Node.js sandbox active')}
              </span>
            ) : (
              <span className="eq-pill amber" style={{ fontSize: 11, padding: '1px 7px' }}>
                {tr('Modo estático (instale Node.js p/ sandbox)', 'Static mode (install Node.js for sandbox)')}
              </span>
            )}
          </div>
        </div>

        {/* Live Progress Strip (ONLY while running) */}
        {progress.running && (
          <div style={{ padding: '12px 16px', borderTop: '1px solid var(--eq-line)', background: 'rgba(0, 102, 255, 0.04)' }}>
            <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', fontSize: 12, fontWeight: 600, marginBottom: 6 }}>
              <span>{pickEn(progress.status_pt, progress.status_en)}</span>
              <span className="mono" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                {progress.last_tps != null && (
                  <span style={{ color: 'var(--eq-green)' }}>
                    <Zap size={11} style={{ verticalAlign: '-1px' }} /> {progress.last_tps} tok/s
                  </span>
                )}
                <span>{progress.percent}%</span>
              </span>
            </div>
            <div className="st-track">
              <div
                className="st-track-fill"
                style={{
                  width: `${Math.max(4, progress.percent)}%`,
                  background: '#0066ff',
                  transition: 'width 0.3s ease',
                }}
              />
            </div>
          </div>
        )}
      </div>

      {/* 2. Podium, Blind A/B Duel, Cross-Provider Judge & Matrix */}
      {activeRun && activeRun.results.length > 0 && (
        <div className="st-panel">
          <div className="st-row" style={{ background: 'var(--eq-green-bg)', alignItems: 'center', gap: 10, flexWrap: 'wrap' }}>
            <div style={{ minWidth: 200, flex: 1 }}>
              <div className="st-row-title" style={{ display: 'flex', alignItems: 'center', gap: 7, flexWrap: 'wrap' }}>
                <Trophy size={14} color="var(--eq-green)" />
                <span>{pickEn(activeRun.suite_label_pt, activeRun.suite_label_en)}</span>
                <span className="eq-pill green">{activeRun.duration_secs}s</span>
                {activeRun.system_context && (
                  <span className={`eq-pill ${loadTone(activeRun.system_context.load_level)}`} style={{ fontSize: 10.5 }}>
                    {pickEn(activeRun.system_context.label_pt, activeRun.system_context.label_en)}
                  </span>
                )}
                {(activeRun.reused_models_count ?? 0) > 0 && (
                  <span className="eq-pill gray" style={{ fontSize: 11 }}>
                    +{tn(activeRun.reused_models_count ?? 0, ['reaproveitado', 'reaproveitados'], ['reused', 'reused'])}
                  </span>
                )}
                <span style={{ fontSize: 11.5, fontWeight: 400, color: 'var(--eq-ink-2)' }}>
                  {fmtTime(activeRun.created_at)}
                </span>
              </div>
              <div className="st-row-sub" style={{ marginTop: 2, color: 'var(--eq-ink-1)' }}>
                {effectiveBlindMode && !blindReveal
                  ? tr('Modo Cego ativo — nomes ocultos até você votar ou revelar.', 'Blind mode active — names stay hidden until you vote or reveal.')
                  : pickEn(activeRun.summary_pt, activeRun.summary_en)}
              </div>
            </div>

            <div style={{ display: 'flex', gap: 6, flexShrink: 0, alignItems: 'center', flexWrap: 'wrap' }}>
              {canBlindDuel && (
                <button
                  type="button"
                  className={`eq-btn sm ${effectiveBlindMode ? 'primary' : 'soft'}`}
                  onClick={() => {
                    setBlindMode((v) => !v);
                    setBlindReveal(false);
                    setInspectedCell(null);
                  }}
                  title={tr('Esconde os nomes dos modelos e mostra respostas lado a lado (A vs B) para voto humano imparcial', 'Hide model names and compare answers side by side (A vs B) for unbiased voting')}
                >
                  {effectiveBlindMode ? <Eye size={12} /> : <EyeOff size={12} />}
                  {effectiveBlindMode ? tr('Ver pódio', 'View podium') : tr('Modo Cego (A vs B)', 'Blind Duel (A vs B)')}
                </button>
              )}

              {!activeRun.cancelled && (
                <button
                  type="button"
                  className={`eq-btn sm ${judgePickerOpen ? 'primary' : 'soft'}`}
                  disabled={busy?.startsWith('judge_')}
                  onClick={() => setJudgePickerOpen((v) => !v)}
                  title={tr('Peça ao Claude, Codex, Antigravity ou GPU Local para julgar semanticamente as respostas', 'Ask Claude, Codex, Antigravity, or Local GPU to score the answers semantically')}
                >
                  <Scale size={12} />
                  {busy?.startsWith('judge_')
                    ? tr('Julgando…', 'Judging…')
                    : activeRun.judge_verdict
                      ? tr('Re-julgar IA', 'Re-judge AI')
                      : tr('Juiz IA', 'AI Judge')}
                </button>
              )}

              {runs.length > 1 && (
                <select
                  className="eq-input"
                  style={{ width: 'auto', fontSize: 11.5, padding: '4px 8px' }}
                  value={activeRun.id}
                  onChange={(e) => {
                    setActiveRunId(e.target.value);
                    setInspectedCell(null);
                    setBlindReveal(false);
                  }}
                >
                  {runs.map((r) => (
                    <option key={r.id} value={r.id}>
                      {pickEn(r.suite_label_pt, r.suite_label_en)} · {fmtTime(r.created_at)}
                      {r.system_context
                        ? ` · ${pickEn(r.system_context.label_pt, r.system_context.label_en).split(' · ')[0]}`
                        : ''}
                      {effectiveBlindMode && !blindReveal ? '' : ` (${r.winner_model || '—'})`}
                    </option>
                  ))}
                </select>
              )}

              {!effectiveBlindMode &&
                !activeRun.cancelled &&
                activeRun.winner_model &&
                (() => {
                  // C13-M11 + C14-M07 + C14-L02: Never offer "Use winner" for cancelled or all-error runs!
                  const winRow = activeRun.results.find(
                    (r) => r.model === activeRun.winner_model && !isArenaResultAllErrors(r)
                  );
                  if (!winRow || isArenaResultCloud(winRow)) return null;
                  const winEp = resolveArenaModelEndpoint(
                    winRow.endpoint_base,
                    activeRun.ollama_base,
                    winRow.origin_inferred_legacy
                  );
                  const winKey = arenaModelHistoryKey(winRow, activeRun.ollama_base);
                  const winIsActive = isArenaLocalModelActive(
                    winRow.model,
                    winEp,
                    data?.active_model,
                    data?.active_model_endpoint
                  );
                  if (winIsActive) return null;
                  return (
                    <button
                      className="eq-btn primary sm"
                      disabled={busy === `act_${winKey}`}
                      onClick={() =>
                        void handleActivateWinner(
                          winRow.model,
                          winRow.endpoint_base,
                          winRow.origin_inferred_legacy,
                          undefined,
                          `act_${winKey}`
                        )
                      }
                    >
                      {tr('Ativar vencedor', 'Use winner')}
                    </button>
                  );
                })()}
            </div>
          </div>

          {legacyActivateConfirm && (
            <div
              style={{
                padding: '10px 16px',
                borderTop: '1px solid var(--eq-line)',
                background: 'rgba(217, 119, 6, 0.08)',
                display: 'flex',
                alignItems: 'center',
                justifyContent: 'space-between',
                gap: 10,
                flexWrap: 'wrap',
                fontSize: 12,
              }}
            >
              <span>
                {tr(
                  `Origem legada desconhecida para "${legacyActivateConfirm.model}". Escolha explicitamente em qual servidor Ollama ativar:`,
                  `Unknown legacy endpoint provenance for "${legacyActivateConfirm.model}". Choose explicitly which Ollama server to activate:`
                )}
              </span>
              <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                {data?.ollama_endpoint && (
                  <button
                    type="button"
                    className="eq-btn primary sm"
                    onClick={() =>
                      void handleActivateWinner(
                        legacyActivateConfirm.model,
                        null,
                        false,
                        data.ollama_endpoint
                      )
                    }
                  >
                    {data.ollama_endpoint}
                  </button>
                )}
                {data?.ollama_endpoint !== 'http://127.0.0.1:11434/v1' && (
                  <button
                    type="button"
                    className="eq-btn soft sm"
                    onClick={() =>
                      void handleActivateWinner(
                        legacyActivateConfirm.model,
                        null,
                        false,
                        'http://127.0.0.1:11434/v1'
                      )
                    }
                  >
                    http://127.0.0.1:11434/v1
                  </button>
                )}
                <button
                  type="button"
                  className="eq-btn ghost sm"
                  onClick={() => setLegacyActivateConfirm(null)}
                >
                  {tr('Cancelar', 'Cancel')}
                </button>
              </div>
            </div>
          )}

          {/* Inline Cross-Provider Judge Picker Strip (only when toggled and not cancelled) */}
          {judgePickerOpen && !activeRun.cancelled && (
            <div
              style={{
                padding: '10px 16px',
                borderTop: '1px solid var(--eq-line)',
                background: 'var(--eq-canvas)',
                display: 'flex',
                alignItems: 'center',
                justifyContent: 'space-between',
                gap: 10,
                flexWrap: 'wrap',
              }}
            >
              <span style={{ fontSize: 12, color: 'var(--eq-ink-2)' }}>
                {tr(
                  'Escolha qual IA vai ler e dar nota semântica (0–100) para cada resposta desta rodada:',
                  'Choose which AI will read and score (0–100) each answer in this run:'
                )}
              </span>
              <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                {architects.map((arch) => (
                  <button
                    key={arch}
                    type="button"
                    className="eq-btn soft sm"
                    disabled={busy !== null}
                    onClick={() => handleJudgeRun(arch)}
                  >
                    <Scale size={11} />{' '}
                    {busy === `judge_${arch}` ? tr('Avaliando…', 'Scoring…') : architectLabel(arch, isEn)}
                  </button>
                ))}
              </div>
            </div>
          )}

          {/* Semantic Judge Verdict Banner (when present, not cancelled, and not hidden in blind mode) */}
          {!activeRun.cancelled && activeRun.judge_verdict && (!effectiveBlindMode || blindReveal) && (
            <div
              style={{
                padding: '10px 16px',
                borderTop: '1px solid var(--eq-line)',
                background: 'rgba(0, 102, 255, 0.045)',
                display: 'flex',
                alignItems: 'flex-start',
                gap: 10,
              }}
            >
              <span className="eq-pill blue" style={{ flexShrink: 0, marginTop: 1 }}>
                {tr('Juiz:', 'Judge:')} {architectLabel(activeRun.judge_verdict.judge_provider, isEn)}
              </span>
              <div style={{ fontSize: 12.5, color: 'var(--eq-ink-1)', lineHeight: 1.45 }}>
                {activeRun.judge_verdict.summary_pt}
              </div>
            </div>
          )}

          {/* BLIND A/B HUMAN DUEL VIEW */}
          {effectiveBlindMode && duelPair ? (() => {
            const [m0, m1] = duelPair;
            // C16-M06 + C17-M04 + C19-M04: Join Blind A/B Duel pairs strictly by trimmed `task_id` across two DISTINCT canonical competitors.
            const duelTasks: ArenaTaskOutcome[] = [];
            const seenTaskIds = new Set<string>();
            for (const t of [...(m0?.tasks ?? []), ...(m1?.tasks ?? [])]) {
              const tid = (t.task_id || '').trim();
              if (tid && !seenTaskIds.has(tid)) {
                seenTaskIds.add(tid);
                duelTasks.push({ ...t, task_id: tid });
              }
            }
            const pairTally = computeArenaBlindDuelPairTally(activeRun, duelPair);
            return (
            <div style={{ padding: '14px 16px', borderTop: '1px solid var(--eq-line)', display: 'flex', flexDirection: 'column', gap: 14 }}>
              <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', flexWrap: 'wrap', gap: 8 }}>
                <div style={{ fontSize: 12, color: 'var(--eq-ink-2)' }}>
                  <strong>{tr('Duelo Cego:', 'Blind Duel:')}</strong>{' '}
                  {tr(
                    `leia Modelo A vs Modelo B em cada tarefa e vote no melhor resultado (${pairTally.eligibleVotesCount}/${pairTally.eligibleTaskIds.length} votadas).`,
                    `compare Model A vs Model B on each task and vote for the best answer (${pairTally.eligibleVotesCount}/${pairTally.eligibleTaskIds.length} voted).`
                  )}
                </div>
                <button
                  type="button"
                  className="eq-btn soft sm"
                  onClick={() => setBlindReveal((v) => !v)}
                >
                  {blindReveal ? <EyeOff size={12} /> : <Eye size={12} />}
                  {blindReveal ? tr('Ocultar nomes', 'Hide names') : tr('Revelar nomes', 'Reveal names')}
                </button>
              </div>

              {blindReveal && pairTally.eligibleVotesCount > 0 && (
                <div
                  style={{
                    padding: '10px 12px',
                    borderRadius: 10,
                    background: 'var(--eq-green-bg)',
                    border: '1px solid var(--eq-ok-line)',
                    display: 'flex',
                    alignItems: 'center',
                    gap: 12,
                    flexWrap: 'wrap',
                    fontSize: 12.5,
                  }}
                >
                  <strong>{tr('Placar Cego:', 'Blind Score:')}</strong>
                  {duelPair.map((mr) => {
                    const mrKey = arenaModelHistoryKey(mr, activeRun.ollama_base);
                    const mrIsCloud = isArenaResultCloud(mr);
                    const mrBadge = cloudProviderBadge(mr.provider_kind, isEn);
                    return (
                      <span key={mrKey} className="eq-pill green mono">
                        {mr.model} ({mrIsCloud ? mrBadge.label : 'Local'}):{' '}
                        {tn(pairTally.counts[mrKey] || 0, ['vitória', 'vitórias'], ['win', 'wins'])}
                      </span>
                    );
                  })}
                  {pairTally.ties > 0 && (
                    <span className="eq-pill gray">
                      {tr('Empates:', 'Ties:')} {pairTally.ties}
                    </span>
                  )}
                </div>
              )}

              {duelTasks.map((tRef) => {
                  const tRefTid = (tRef.task_id || '').trim();
                  const flipped = isFlippedPair(activeRun.id, tRefTid);
                  const leftModel = flipped ? m1 : m0;
                  const rightModel = flipped ? m0 : m1;
                  const leftKey = arenaModelHistoryKey(leftModel, activeRun.ollama_base);
                  const rightKey = arenaModelHistoryKey(rightModel, activeRun.ollama_base);
                  const leftTask = leftModel.tasks.find((t) => (t.task_id || '').trim() === tRefTid);
                  const rightTask = rightModel.tasks.find((t) => (t.task_id || '').trim() === tRefTid);
                  const pairIncomplete = !leftTask || !rightTask;
                  const currentVote = resolveNormalizedArenaBlindVote(activeRun.blind_votes, tRefTid);
                  const leftVoted = resolveArenaBlindVoteMatchesTarget(currentVote, leftModel, activeRun);
                  const rightVoted = resolveArenaBlindVoteMatchesTarget(currentVote, rightModel, activeRun);
                  const leftRevealLabel = `${leftModel.model} (${isArenaResultCloud(leftModel) ? cloudProviderBadge(leftModel.provider_kind, isEn).label : 'Local'})`;
                  const rightRevealLabel = `${rightModel.model} (${isArenaResultCloud(rightModel) ? cloudProviderBadge(rightModel.provider_kind, isEn).label : 'Local'})`;

                  return (
                    <div
                      key={tRef.task_id}
                      style={{
                        border: '1px solid var(--eq-line)',
                        borderRadius: 10,
                        overflow: 'hidden',
                        background: 'var(--eq-canvas)',
                      }}
                    >
                      <div
                        style={{
                          padding: '8px 12px',
                          borderBottom: '1px solid var(--eq-line)',
                          background: 'var(--eq-surface)',
                          display: 'flex',
                          justifyContent: 'space-between',
                          alignItems: 'center',
                          flexWrap: 'wrap',
                          gap: 8,
                        }}
                      >
                        <div>
                          <span style={{ fontSize: 12.5, fontWeight: 600 }}>{tRef.task_title}</span>
                          <span className="eq-pill gray" style={{ marginLeft: 7, fontSize: 10 }}>
                            {tRef.category}
                          </span>
                        </div>
                        <div style={{ display: 'flex', gap: 5 }}>
                          <button
                            type="button"
                            disabled={pairIncomplete || busy === `vote_${tRef.task_id}`}
                            className={`eq-btn sm ${leftVoted ? 'primary' : 'soft'}`}
                            onClick={() => handleBlindVote(tRef.task_id, leftKey)}
                          >
                            {blindReveal ? leftRevealLabel : tr('Modelo A', 'Model A')} {tr('melhor', 'better')}
                          </button>
                          <button
                            type="button"
                            disabled={pairIncomplete || busy === `vote_${tRef.task_id}`}
                            className={`eq-btn sm ${currentVote === 'tie' ? 'primary' : 'soft'}`}
                            onClick={() => handleBlindVote(tRef.task_id, 'tie')}
                          >
                            {tr('Empate', 'Tie')}
                          </button>
                          <button
                            type="button"
                            disabled={pairIncomplete || busy === `vote_${tRef.task_id}`}
                            className={`eq-btn sm ${rightVoted ? 'primary' : 'soft'}`}
                            onClick={() => handleBlindVote(tRef.task_id, rightKey)}
                          >
                            {blindReveal ? rightRevealLabel : tr('Modelo B', 'Model B')} {tr('melhor', 'better')}
                          </button>
                        </div>
                      </div>

                      <div
                        style={{
                          display: 'grid',
                          gridTemplateColumns: 'repeat(auto-fit, minmax(260px, 1fr))',
                          gap: 10,
                          padding: 10,
                        }}
                      >
                        {[
                          { label: tr('Modelo A', 'Model A'), reveal: leftRevealLabel, mr: leftModel, outcome: leftTask },
                          { label: tr('Modelo B', 'Model B'), reveal: rightRevealLabel, mr: rightModel, outcome: rightTask },
                        ].map((side) => {
                          const isVoted = resolveArenaBlindVoteMatchesTarget(currentVote, side.mr, activeRun);
                          return (
                            <div
                              key={side.label}
                              style={{
                                padding: 10,
                                borderRadius: 8,
                                background: 'var(--eq-surface)',
                                border: isVoted ? '1.5px solid var(--eq-green)' : '1px solid var(--eq-line)',
                              }}
                            >
                              <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginBottom: 6 }}>
                                <span style={{ fontSize: 12, fontWeight: 600 }} className={blindReveal ? 'mono' : ''}>
                                  {blindReveal ? `${side.label} → ${side.reveal}` : side.label}
                                </span>
                                {side.outcome && (
                                  <span style={{ fontSize: 11, color: 'var(--eq-ink-3)', fontVariantNumeric: 'tabular-nums' }}>
                                    {(side.outcome.duration_ms / 1000).toFixed(1)}s · {side.outcome.tokens_per_sec.toFixed(0)} t/s
                                  </span>
                                )}
                              </div>
                              <pre className="eq-code-box" style={{ maxHeight: 165, overflow: 'auto', margin: 0, fontSize: 11.5 }}>
                                {side.outcome?.error || side.outcome?.output_preview || tr('(vazio)', '(empty)')}
                              </pre>
                            </div>
                          );
                        })}
                      </div>
                    </div>
                  );
                })}
            </div>
            );
          })() : (
            <>
              {/* Local vs Cloud Head-to-Head Summary Banner (only when both Local & Cloud ran together!) */}
              {(() => {
                const bestLocal = activeRun.results.find((r) => !isArenaResultCloud(r));
                const bestCloud = activeRun.results.find((r) => isArenaResultCloud(r));
                if (!bestLocal || !bestCloud) return null;
                const parityPct = bestCloud.overall_score > 0
                  ? Math.round((bestLocal.overall_score / bestCloud.overall_score) * 100)
                  : 0;
                const localWinsTasks = bestLocal.tasks.filter((t) => t.strict_passed).length;
                return (
                  <div
                    style={{
                      padding: '9px 16px',
                      borderTop: '1px solid var(--eq-line)',
                      background: 'rgba(21, 128, 61, 0.045)',
                      display: 'flex',
                      alignItems: 'center',
                      justifyContent: 'space-between',
                      gap: 10,
                      flexWrap: 'wrap',
                      fontSize: 12,
                    }}
                  >
                    <span>
                      <strong>{tr('Local vs Nuvem:', 'Local vs Cloud:')}</strong>{' '}
                      <span className="mono">{bestLocal.model}</span> ($0){' '}
                      {tr('atingiu', 'reached')} <strong>{parityPct}%</strong> {tr('da nota de', 'of the score of')}{' '}
                      <span className="mono">{bestCloud.model}</span> ({fmtBenchUsd(bestCloud.est_cost_usd, isEn)} {tr('equiv', 'equiv')} · {bestCloud.avg_latency_secs.toFixed(1)}s)
                      {localWinsTasks > 0
                        ? tr(
                            ` — ${localWinsTasks}/${bestLocal.tasks.length} resolvidas de graça na GPU!`,
                            ` — ${localWinsTasks}/${bestLocal.tasks.length} solved free on your GPU!`
                          )
                        : '.'}
                    </span>
                  </div>
                );
              })()}

              {/* Ranked Podium Rows */}
              {activeRun.results.map((mr) => {
                const isCloud = isArenaResultCloud(mr);
                const provBadge = cloudProviderBadge(mr.provider_kind, isEn);
                const hKey = arenaModelHistoryKey(mr, activeRun.ollama_base);
                const jScore = resolveArenaJudgeEntry(
                  activeRun.judge_verdict?.model_scores,
                  mr,
                  activeRun
                );
                const jNote = resolveArenaJudgeEntry(
                  activeRun.judge_verdict?.model_notes,
                  mr,
                  activeRun
                );
                const bWins = blindTally.counts[hKey] || 0;
                const mCtx = isCloud ? null : (mr.system_context ?? activeRun.system_context ?? null);
                const rowEp = resolveArenaModelEndpoint(
                  mr.endpoint_base,
                  activeRun.ollama_base,
                  mr.origin_inferred_legacy
                );
                const rowIsActive =
                  !isCloud &&
                  isArenaLocalModelActive(
                    mr.model,
                    rowEp,
                    data?.active_model,
                    data?.active_model_endpoint
                  );
                const hist = historyByModel[hKey] ?? [];
                const histOpen = expandedHistoryModel === hKey;
                const minTps = hist.length > 1 ? Math.min(...hist.map((h) => h.tps)) : 0;
                const maxTps = hist.length > 1 ? Math.max(...hist.map((h) => h.tps)) : 0;

                return (
                  <div key={hKey} style={{ borderBottom: '1px solid var(--eq-line)' }}>
                    <div className="st-row" style={{ alignItems: 'center', borderBottom: 'none' }}>
                      <div style={{ display: 'flex', alignItems: 'center', gap: 10, minWidth: 0, flex: 1 }}>
                        <span className={`eq-pill ${mr.rank === 1 ? 'green' : 'gray'}`}>#{mr.rank}</span>
                        <div style={{ minWidth: 0 }}>
                          <div className="st-row-title mono" style={{ fontSize: 13, display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                            <span>{mr.model}</span>
                            <span className={`eq-pill ${provBadge.tone}`} style={{ fontFamily: 'inherit', fontSize: 11 }}>
                              {isCloud
                                ? `${provBadge.label} · ${fmtBenchUsd(mr.est_cost_usd, isEn)}`
                                : provBadge.label}
                            </span>
                            {isCloud && mr.resolved_model && mr.resolved_model !== mr.model && (
                              <span style={{ fontSize: 11, fontWeight: 400, color: 'var(--eq-ink-3)' }}>
                                ({mr.resolved_model})
                              </span>
                            )}
                            {rowIsActive && (
                              <span className="eq-pill green" style={{ fontFamily: 'inherit' }}>
                                {tr('Ativo', 'Active')}
                              </span>
                            )}
                            {mr.reused_from_run_id && (
                              <span
                                className="eq-pill gray"
                                style={{ fontFamily: 'inherit', fontSize: 11 }}
                                title={tr(
                                  `Nota reaproveitada da rodada ${mr.reused_from_run_id} (${fmtTime(mr.tested_at)})`,
                                  `Score reused from run ${mr.reused_from_run_id} (${fmtTime(mr.tested_at)})`
                                )}
                              >
                                {tr('Reaproveitado', 'Reused')}
                                {mr.tested_at ? ` · ${fmtTime(mr.tested_at)}` : ''}
                              </span>
                            )}
                            {activeRun.rubric_version === 'v2_unified_50_25_15_10' && mr.tasks.length > 0 && (
                              <span
                                className={`eq-pill ${scoreTone(mr.strict_pass_rate_pct ?? 0)}`}
                                style={{ fontFamily: 'inherit', fontSize: 11 }}
                                title={tr('Taxa estrita pass@1 (Corretude >= 80 e Formato >= 70)', 'Strict pass@1 rate (Correctness >= 80 and Format >= 70)')}
                              >
                                pass@1: {mr.strict_pass_count ?? 0}/{mr.tasks.length} ({Math.round(mr.strict_pass_rate_pct ?? 0)}%)
                              </span>
                            )}
                            {jScore != null && (
                              <span className="eq-pill blue" style={{ fontFamily: 'inherit' }}>
                                {tr('Juiz:', 'Judge:')} {Math.round(jScore)}/100
                              </span>
                            )}
                            {bWins > 0 && (
                              <span className="eq-pill amber" style={{ fontFamily: 'inherit' }}>
                                {tr('Cego:', 'Blind:')} {bWins}
                              </span>
                            )}
                            {hist.length > 1 && (
                              <button
                                type="button"
                                className="eq-pill blue"
                                style={{ fontFamily: 'inherit', fontSize: 11, cursor: 'pointer', border: 'none' }}
                                onClick={() => setExpandedHistoryModel(histOpen ? null : hKey)}
                                title={tr('Ver histórico de velocidade e carga em múltiplas rodadas', 'View speed and system load history across runs')}
                              >
                                {tn(hist.length, ['rodada', 'rodadas'], ['run', 'runs'])} ({minTps.toFixed(0)}–{maxTps.toFixed(0)} t/s)
                              </button>
                            )}
                          </div>
                          <div className="st-row-sub" style={{ fontVariantNumeric: 'tabular-nums' }}>
                            {activeRun.rubric_version === 'v2_unified_50_25_15_10' ? (
                              <>
                                {tr('Corretude', 'Correctness')} <strong>{Math.round(mr.correctness_avg ?? 0)}%</strong> ·{' '}
                                {tr('Formato', 'Format')} {Math.round(mr.compliance_avg ?? 0)}% · Edge {Math.round(mr.resilience_avg ?? 0)}% ·{' '}
                                {mr.speed_avg_tps.toFixed(0)} tok/s · {mr.avg_latency_secs.toFixed(1)}s {tr('médios', 'avg')}
                              </>
                            ) : (
                              <>
                                {tr('Qualidade', 'Quality')} {mr.quality_avg.toFixed(0)}/100 · {mr.checks_passed}/{mr.checks_total} checks ({mr.pass_rate_pct.toFixed(0)}%) ·{' '}
                                {mr.speed_avg_tps.toFixed(0)} tok/s · {mr.avg_latency_secs.toFixed(1)}s {tr('médios', 'avg')}
                              </>
                            )}
                          </div>
                          {mCtx && (
                            <div style={{ fontSize: 11, color: 'var(--eq-ink-3)', marginTop: 2, display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                              <span className={`eq-pill ${loadTone(mCtx.load_level)}`} style={{ fontSize: 11, padding: '0px 6px' }}>
                                {pickEn(mCtx.label_pt, mCtx.label_en)}
                              </span>
                              {mCtx.vram_used_gb != null && mCtx.vram_total_gb != null && (
                                <span className="mono" style={{ fontSize: 11 }}>
                                  VRAM {mCtx.vram_used_gb.toFixed(1)}/{mCtx.vram_total_gb.toFixed(0)} GB
                                </span>
                              )}
                            </div>
                          )}
                          {jNote && (
                            <div style={{ fontSize: 11.5, color: 'var(--eq-ink-2)', marginTop: 3 }}>
                              “{jNote}”
                            </div>
                          )}
                        </div>
                      </div>
                      <div style={{ display: 'flex', alignItems: 'center', gap: 10, flexShrink: 0 }}>
                        <div style={{ textAlign: 'right', fontVariantNumeric: 'tabular-nums' }}>
                          <div style={{ fontSize: 18, fontWeight: 700, letterSpacing: '-0.02em' }}>
                            {mr.overall_score.toFixed(1)}
                            <span style={{ fontSize: 11, fontWeight: 400, color: 'var(--eq-ink-3)' }}>/100</span>
                          </div>
                        </div>
                        {!isCloud && !rowIsActive && (
                          <button
                            className="eq-btn soft sm"
                            disabled={busy === `act_${hKey}`}
                            onClick={() =>
                              void handleActivateWinner(
                                mr.model,
                                mr.endpoint_base,
                                mr.origin_inferred_legacy,
                                undefined,
                                `act_${hKey}`
                              )
                            }
                          >
                            {tr('Usar', 'Use')}
                          </button>
                        )}
                      </div>
                    </div>

                    {/* Expandable Multi-Run Load Comparison History for this Model */}
                    {histOpen && hist.length > 1 && (
                      <div
                        style={{
                          padding: '8px 16px 12px 54px',
                          background: 'var(--eq-canvas)',
                          borderTop: '1px solid var(--eq-line)',
                        }}
                      >
                        <div style={{ fontSize: 11, fontWeight: 600, color: 'var(--eq-ink-3)', textTransform: 'uppercase', letterSpacing: '0.03em', marginBottom: 6 }}>
                          {tr(
                            `Histórico de ${mr.model} em "${activeRun.suite_label_pt}" sob diferentes cargas`,
                            `History for ${mr.model} on "${pickEn(activeRun.suite_label_pt, activeRun.suite_label_en, true)}" under different loads`
                          )}
                        </div>
                        <div style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
                          {hist.map((h) => (
                            <div
                              key={h.runId}
                              style={{
                                display: 'flex',
                                alignItems: 'center',
                                justifyContent: 'space-between',
                                gap: 10,
                                fontSize: 11.5,
                                fontVariantNumeric: 'tabular-nums',
                                padding: '4px 8px',
                                borderRadius: 7,
                                background: 'var(--eq-card)',
                                border: '1px solid var(--eq-line)',
                                flexWrap: 'wrap',
                              }}
                            >
                              <span style={{ color: 'var(--eq-ink-2)' }}>{fmtTime(h.at)}</span>
                              <strong>{h.score.toFixed(1)}/100</strong>
                              <span className="mono">{h.tps.toFixed(1)} tok/s · {h.latency.toFixed(1)}s</span>
                              <span className={`eq-pill ${loadTone(h.loadLevel)}`} style={{ fontSize: 11 }}>
                                {h.loadLabel}
                              </span>
                            </div>
                          ))}
                        </div>
                      </div>
                    )}
                  </div>
                );
              })}

              {/* Interactive Task × Model Comparison Matrix */}
              {activeRun.results.some((mr) => (mr.tasks?.length ?? 0) > 0) && (
                <div style={{ padding: '12px 16px', borderTop: '1px solid var(--eq-line)', overflowX: 'auto' }}>
                  <div style={{ fontSize: 11, fontWeight: 600, color: 'var(--eq-ink-3)', textTransform: 'uppercase', letterSpacing: '0.03em', marginBottom: 8 }}>
                    {tr(
                      'Matriz Tarefa × Modelo (clique em qualquer nota para ver a resposta e as checagens)',
                      'Task × Model Matrix (click any score to inspect the response and checks)'
                    )}
                  </div>
                  <table style={{ width: '100%', borderCollapse: 'collapse', fontSize: 12 }}>
                    <thead>
                      <tr style={{ borderBottom: '1px solid var(--eq-line)', textAlign: 'left', color: 'var(--eq-ink-3)' }}>
                        <th style={{ padding: '6px 8px 6px 0', fontWeight: 600 }}>{tr('Tarefa', 'Task')}</th>
                        {activeRun.results.map((mr) => {
                          const colKey = arenaModelHistoryKey(mr, activeRun.ollama_base);
                          const colBadge = cloudProviderBadge(mr.provider_kind, isEn);
                          return (
                            <th key={colKey} className="mono" style={{ padding: '6px 8px', fontWeight: 600, fontSize: 11.5 }}>
                              {mr.model}
                              <span style={{ fontFamily: 'inherit', fontWeight: 400, opacity: 0.65, marginLeft: 4 }}>
                                ({isArenaResultCloud(mr) ? colBadge.label : 'Local'})
                              </span>
                            </th>
                          );
                        })}
                      </tr>
                    </thead>
                    <tbody>
                      {(() => {
                        // C16-M06: Join comparison matrix rows strictly by `task_id` across all competitors!
                        const matrixTasks: ArenaTaskOutcome[] = [];
                        const seenIds = new Set<string>();
                        for (const mr of activeRun.results) {
                          for (const t of mr.tasks || []) {
                            if (t.task_id && !seenIds.has(t.task_id)) {
                              seenIds.add(t.task_id);
                              matrixTasks.push(t);
                            }
                          }
                        }
                        return matrixTasks.map((tRef) => (
                          <tr key={tRef.task_id} style={{ borderBottom: '1px solid var(--eq-line)' }}>
                            <td style={{ padding: '7px 8px 7px 0', color: 'var(--eq-ink-1)' }}>
                              <div style={{ fontWeight: 500 }}>{tRef.task_title}</div>
                              <div style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>{tRef.category}</div>
                            </td>
                            {activeRun.results.map((mr) => {
                              const colKey = arenaModelHistoryKey(mr, activeRun.ollama_base);
                              const colLabel = isArenaResultCloud(mr)
                                ? cloudProviderBadge(mr.provider_kind, isEn).label
                                : 'Local';
                              const cell = mr.tasks.find((t) => t.task_id === tRef.task_id);
                              if (!cell) return <td key={colKey} style={{ padding: '7px 8px' }}>—</td>;
                            const selected =
                              inspectedCell?.targetKey === colKey &&
                              inspectedCell?.outcome.task_id === cell.task_id;
                            return (
                              <td key={colKey} style={{ padding: '7px 8px' }}>
                                <button
                                  type="button"
                                  className={`eq-pill ${scoreTone(cell.total_score)}`}
                                  style={{
                                    cursor: 'pointer',
                                    border: selected ? '1.5px solid var(--eq-ink-1)' : '1px solid transparent',
                                    fontVariantNumeric: 'tabular-nums',
                                  }}
                                  onClick={() =>
                                    setInspectedCell({
                                      targetKey: colKey,
                                      model: mr.model,
                                      providerLabel: colLabel,
                                      outcome: cell,
                                    })
                                  }
                                >
                                  {activeRun.rubric_version === 'v2_unified_50_25_15_10'
                                    ? `${cell.strict_passed ? '✓' : '✗'} ${cell.total_score} · ${cell.tokens_per_sec.toFixed(0)} t/s`
                                    : `${cell.total_score} · ${cell.tokens_per_sec.toFixed(0)} t/s`}
                                </button>
                              </td>
                            );
                          })}
                          </tr>
                        ));
                      })()}
                    </tbody>
                  </table>

                  {/* Side-by-side Response & Check Inspector */}
                  {inspectedCell && (
                    <div
                      style={{
                        marginTop: 12,
                        padding: 12,
                        borderRadius: 10,
                        background: 'var(--eq-canvas)',
                        border: '1px solid var(--eq-line)',
                      }}
                    >
                      <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginBottom: 8, gap: 8, flexWrap: 'wrap' }}>
                        <div style={{ fontSize: 12.5, fontWeight: 600, display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                          <span className="mono">{inspectedCell.model}</span>
                          <span className="eq-pill gray" style={{ fontSize: 11 }}>{inspectedCell.providerLabel}</span>
                          <span>— {inspectedCell.outcome.task_title}</span>
                          {(() => {
                            const vb = verifierLabel(inspectedCell.outcome.verified_by, isEn);
                            return vb ? (
                              <span className={`eq-pill ${vb.tone}`} style={{ fontSize: 11 }}>
                                {vb.text}
                              </span>
                            ) : null;
                          })()}
                          <span style={{ fontWeight: 400, color: 'var(--eq-ink-3)' }}>
                            {inspectedCell.outcome.tokens_per_sec} tok/s · {(inspectedCell.outcome.duration_ms / 1000).toFixed(1)}s
                          </span>
                        </div>
                        <button className="st-icon-btn" aria-label={tr('Fechar', 'Close')} onClick={() => setInspectedCell(null)}>
                          <X size={13} />
                        </button>
                      </div>

                      {inspectedCell.outcome.verified_by && (
                        <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap', marginBottom: 8, fontSize: 11, fontVariantNumeric: 'tabular-nums' }}>
                          <span className={`eq-pill ${scoreTone(inspectedCell.outcome.correctness_score ?? 0)}`}>
                            {tr('Corretude (50%):', 'Correctness (50%):')} {inspectedCell.outcome.correctness_score ?? 0}
                          </span>
                          <span className={`eq-pill ${scoreTone(inspectedCell.outcome.compliance_score ?? 0)}`}>
                            {tr('Formato (25%):', 'Format (25%):')} {inspectedCell.outcome.compliance_score ?? 0}
                          </span>
                          <span className={`eq-pill ${scoreTone(inspectedCell.outcome.resilience_score ?? 0)}`}>
                            Edge-Cases (15%): {inspectedCell.outcome.resilience_score ?? 0}
                          </span>
                          <span className="eq-pill gray">
                            {tr('Eficiência (10%):', 'Efficiency (10%):')} {inspectedCell.outcome.efficiency_score ?? 0}
                          </span>
                        </div>
                      )}

                      <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap', marginBottom: 8 }}>
                        {inspectedCell.outcome.checks.map((c) => (
                          <span
                            key={c.label}
                            className={`eq-pill ${c.passed ? 'green' : 'red'}`}
                            style={{ display: 'inline-flex', alignItems: 'center', gap: 4, fontSize: 11 }}
                          >
                            {c.passed ? <CheckCircle2 size={11} /> : <XCircle size={11} />}
                            {c.label}
                          </span>
                        ))}
                      </div>

                      {inspectedCell.outcome.error ? (
                        <div style={{ fontSize: 12, color: 'var(--eq-red)' }}>{inspectedCell.outcome.error}</div>
                      ) : (
                        <pre className="eq-code-box" style={{ maxHeight: 170, overflow: 'auto', margin: 0 }}>
                          {inspectedCell.outcome.output_preview || tr('(vazio)', '(empty)')}
                        </pre>
                      )}
                    </div>
                  )}
                </div>
              )}
            </>
          )}
        </div>
      )}

      {/* 3. Suite Tasks List (Toggle / Provenance / Delete) */}
      <div className="st-panel">
        <div className="st-row" style={{ background: 'var(--eq-canvas)' }}>
          <div style={{ fontSize: 12, fontWeight: 600, color: 'var(--eq-ink-2)' }}>
            {tr(
              `Tarefas nesta suite (${suiteTasks.filter((t) => t.enabled).length} ativas de ${suiteTasks.length})`,
              `Tasks in this suite (${suiteTasks.filter((t) => t.enabled).length} active of ${suiteTasks.length})`
            )}
          </div>
          {selectedSuite === 'personal' && suiteTasks.length === 0 && (
            <div style={{ display: 'flex', gap: 6 }}>
              <button className="eq-btn soft sm" onClick={() => setProfileOpen(true)}>
                <SlidersHorizontal size={12} /> {tr('Personalizar em 10s', 'Customize in 10s')}
              </button>
              <button className="eq-btn primary sm" onClick={() => setCoDesignOpen(true)}>
                <Wand2 size={12} /> {tr('Co-criar com IA', 'Co-design with AI')}
              </button>
            </div>
          )}
        </div>

        {suiteTasks.length === 0 ? (
          <div className="eq-empty" style={{ padding: 22 }}>
            {selectedSuite === 'personal'
              ? tr(
                  'Clique em "Personalizar" (DNA do Repo + Perfil) ou "Co-criar com IA" para gerar tarefas sob medida.',
                  'Click "Customize" (Repo DNA + Profile) or "Co-design with AI" to generate tailored tasks.'
                )
              : tr(
                  'Nenhuma tarefa customizada ainda — clique em "+ Nova tarefa" para testar seus próprios prompts.',
                  'No custom tasks yet — click "+ New task" to benchmark your own prompts.'
                )}
          </div>
        ) : (
          suiteTasks.map((t) => {
            const badge = curatedBadge(t.curated_by, tr);
            return (
              <div key={t.id} className="st-row" style={{ opacity: t.enabled ? 1 : 0.52 }}>
                <div style={{ display: 'flex', alignItems: 'flex-start', gap: 10, flex: 1, minWidth: 0 }}>
                  <input
                    type="checkbox"
                    checked={t.enabled}
                    onChange={() => handleToggleTask(t)}
                    style={{ marginTop: 4, cursor: 'pointer' }}
                  />
                  <div style={{ minWidth: 0 }}>
                    <div className="st-row-title" style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                      <span>{t.title}</span>
                      <span className="eq-pill gray" style={{ fontSize: 11 }}>{t.category}</span>
                      {badge && (
                        <span className={`eq-pill ${badge.tone}`} style={{ fontSize: 11 }}>
                          {badge.label}
                        </span>
                      )}
                      {t.require_json && <span className="eq-pill blue" style={{ fontSize: 11 }}>JSON</span>}
                      {t.max_words && <span className="eq-pill gray" style={{ fontSize: 11 }}>≤{t.max_words}w</span>}
                      <span style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>
                        {tr('peso', 'weight')} {t.weight}×
                      </span>
                    </div>
                    <div className="st-row-sub" style={{ marginTop: 2 }}>
                      {t.prompt.length > 135 ? `${t.prompt.slice(0, 135)}…` : t.prompt}
                    </div>
                  </div>
                </div>
                {!t.is_builtin && (
                  <button
                    className="st-icon-btn"
                    title={tr('Remover tarefa', 'Remove task')}
                    aria-label={tr('Remover tarefa', 'Remove task')}
                    onClick={() => handleDeleteTask(t.id)}
                  >
                    <Trash2 size={13} />
                  </button>
                )}
              </div>
            );
          })
        )}
      </div>

      {/* MODAL 1: Day-0 10-Second Personalization (Profile + Real Repo DNA + Prompt Replay) */}
      <Overlay
        open={profileOpen}
        onClose={() => setProfileOpen(false)}
        variant="modal"
        ariaLabel={tr('Personalizar Arena', 'Customize Arena')}
        style={{ maxWidth: 520 }}
      >
        <div className="st-drawer-head">
          <h3 className="st-drawer-title">{tr('Personalizar Arena em 10 segundos', 'Customize Arena in 10 seconds')}</h3>
          <button className="st-icon-btn" aria-label={tr('Fechar', 'Close')} onClick={() => setProfileOpen(false)}>
            <X size={14} />
          </button>
        </div>
        <form
          onSubmit={handleGenerateProfileSuite}
          style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 12 }}
        >
          <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', lineHeight: 1.45 }}>
            {tr(
              'Funciona mesmo no Dia 0 (zero histórico). Combina seu perfil, o DNA real do seu repositório (arquivos + commits) e pedidos recentes sanitizados.',
              'Works even on Day 0. Combines your role, real repository DNA (files + commits), and sanitized recent requests.'
            )}
          </div>

          <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 10 }}>
            <div>
              <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                {tr('Seu papel principal', 'Primary role')}
              </label>
              <select className="eq-input" value={pRole} onChange={(e) => setPRole(e.target.value)}>
                {ROLE_OPTIONS.map((r) => (
                  <option key={r.id} value={r.id}>
                    {isEn ? r.en : r.pt}
                  </option>
                ))}
              </select>
            </div>
            <div>
              <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                {tr('Idioma das respostas', 'Response language')}
              </label>
              <select className="eq-input" value={pLang} onChange={(e) => setPLang(e.target.value)}>
                <option value="pt">Português (Brasil)</option>
                <option value="en">English</option>
              </select>
            </div>
          </div>

          <div>
            <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
              {tr('Stack principal (11+ linguagens)', 'Primary stack (11+ languages)')}
            </label>
            <select className="eq-input" value={pStack} onChange={(e) => setPStack(e.target.value)}>
              {STACK_OPTIONS.map((s) => (
                <option key={s.id} value={s.id}>
                  {isEn ? s.en : s.pt}
                </option>
              ))}
            </select>
          </div>

          <div>
            <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
              {tr('Pasta do projeto para ler DNA real (opcional)', 'Project folder to scan repo DNA (optional)')}
            </label>
            {detectedRepos.length > 0 && (
              <div style={{ display: 'flex', gap: 5, flexWrap: 'wrap', marginBottom: 6 }}>
                {detectedRepos.slice(0, 5).map((r) => (
                  <button
                    key={r.path}
                    type="button"
                    className={`eq-btn sm ${pRepoPath === r.path ? 'primary' : 'soft'}`}
                    style={{ fontSize: 11, padding: '2px 8px' }}
                    onClick={() => {
                      pRepoTouchedRef.current = true;
                      setPRepoPath(r.path);
                    }}
                  >
                    {r.name}
                  </button>
                ))}
              </div>
            )}
            <input
              className="eq-input mono"
              placeholder={tr('Ex: D:/Dev/meu-projeto', 'e.g. D:/Dev/my-project')}
              value={pRepoPath}
              onChange={(e) => {
                pRepoTouchedRef.current = true;
                setPRepoPath(e.target.value);
              }}
            />
          </div>

          <label style={{ display: 'flex', alignItems: 'center', gap: 8, fontSize: 12.5, cursor: 'pointer' }}>
            <input
              type="checkbox"
              checked={pIncludeReplay}
              onChange={(e) => setPIncludeReplay(e.target.checked)}
            />
            {tr(
              'Incluir replay sanitizado dos meus pedidos recentes no Claude / Antigravity (chaves e e-mails removidos)',
              'Include sanitized replay of my recent Claude / Antigravity prompts (keys and emails stripped)'
            )}
          </label>

          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
            <button type="button" className="eq-btn soft" onClick={() => setProfileOpen(false)}>
              {tr('Cancelar', 'Cancel')}
            </button>
            <button type="submit" className="eq-btn primary" disabled={busy === 'profile'}>
              <Sparkles size={12} /> {busy === 'profile' ? tr('Gerando suite…', 'Generating suite…') : tr('Gerar minha suite', 'Generate my suite')}
            </button>
          </div>
        </form>
      </Overlay>

      {/* MODAL 2: Co-Design with Claude / Codex / Antigravity / Local + 1-Click MCP Prompt */}
      <Overlay
        open={coDesignOpen}
        onClose={() => setCoDesignOpen(false)}
        variant="modal"
        ariaLabel={tr('Co-criar Benchmark', 'Co-design Benchmark')}
        style={{ maxWidth: 540 }}
      >
        <div className="st-drawer-head">
          <h3 className="st-drawer-title">{tr('Co-criar Benchmark com sua IA', 'Co-design Benchmark with your AI')}</h3>
          <button className="st-icon-btn" aria-label={tr('Fechar', 'Close')} onClick={() => setCoDesignOpen(false)}>
            <X size={14} />
          </button>
        </div>
        <form
          onSubmit={handleCoDesignSubmit}
          style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 12 }}
        >
          <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', lineHeight: 1.45 }}>
            {tr(
              'O Equinox envia um dossiê enxuto e sanitizado (DNA do repo + histórico real + falhas antigas da GPU local) para a IA escolhida desenhar 5 desafios sob medida.',
              'Equinox sends a lean sanitized brief (repo DNA + real history + past local GPU misses) to your chosen AI to design 5 tailored challenges.'
            )}
          </div>

          <div>
            <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 6 }}>
              {tr('Escolha o arquiteto', 'Choose the architect')}
            </label>
            <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
              {architects.map((arch) => (
                <button
                  key={arch}
                  type="button"
                  className={`eq-btn sm ${coArchitect === arch ? 'primary' : 'soft'}`}
                  onClick={() => {
                    coArchitectTouchedRef.current = true;
                    setCoArchitect(arch);
                  }}
                >
                  {coArchitect === arch && <Check size={11} />}
                  {architectLabel(arch, isEn)}
                </button>
              ))}
            </div>
          </div>

          <div style={{ display: 'grid', gridTemplateColumns: '1fr 125px', gap: 8 }}>
            <div>
              <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                {tr('Projeto alvo (opcional)', 'Target project (optional)')}
              </label>
              <input
                className="eq-input mono"
                placeholder={tr('Ex: D:/Dev/meu-projeto', 'e.g. D:/Dev/my-project')}
                value={coRepoPath}
                onChange={(e) => {
                  coRepoTouchedRef.current = true;
                  setCoRepoPath(e.target.value);
                }}
              />
            </div>
            <div>
              <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                {tr('Idioma', 'Language')}
              </label>
              <select className="eq-input" value={coLang} onChange={(e) => setCoLang(e.target.value)}>
                <option value="pt">PT-BR</option>
                <option value="en">EN</option>
              </select>
            </div>
          </div>

          {detectedRepos.length > 0 && (
            <div style={{ display: 'flex', gap: 5, flexWrap: 'wrap', marginTop: -6 }}>
              {detectedRepos.slice(0, 5).map((r) => (
                <button
                  key={r.path}
                  type="button"
                  className={`eq-btn sm ${coRepoPath === r.path ? 'primary' : 'soft'}`}
                  style={{ fontSize: 11, padding: '2px 8px' }}
                  onClick={() => {
                    coRepoTouchedRef.current = true;
                    setCoRepoPath(r.path);
                  }}
                >
                  {r.name}
                </button>
              ))}
            </div>
          )}

          <div>
            <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
              {tr('Foco extra (opcional)', 'Extra focus (optional)')}
            </label>
            <input
              className="eq-input"
              placeholder={tr('Ex: priorizar testes Vitest, refatoração de hooks React e migrações SQL', 'e.g. prioritize Vitest tests, React hooks refactoring, and SQL migrations')}
              value={coFocusNote}
              onChange={(e) => setCoFocusNote(e.target.value)}
            />
          </div>

          {/* Direct MCP Bridge Box for already-warm Claude/Codex/Antigravity chats */}
          <div
            style={{
              padding: '10px 12px',
              borderRadius: 10,
              background: 'var(--eq-canvas)',
              border: '1px solid var(--eq-line)',
              display: 'flex',
              alignItems: 'center',
              justifyContent: 'space-between',
              gap: 10,
            }}
          >
            <div style={{ fontSize: 11.5, color: 'var(--eq-ink-2)', lineHeight: 1.4 }}>
              <strong>{tr('Dica (MCP ao vivo):', 'Tip (live MCP):')}</strong>{' '}
              {tr(
                'já está numa sessão ativa no Claude, Codex ou Antigravity? Copie o comando para chamar ',
                'already in an active Claude, Codex, or Antigravity session? Copy the prompt to call '
              )}
              <code className="mono">equinox_arena_curate</code>.
            </div>
            <button
              type="button"
              className="eq-btn soft sm"
              style={{ flexShrink: 0 }}
              onClick={handleCopyMcpPrompt}
            >
              {mcpCopied ? <Check size={12} /> : <Copy size={12} />}
              {mcpCopied ? tr('Copiado!', 'Copied!') : tr('Copiar prompt MCP', 'Copy MCP prompt')}
            </button>
          </div>

          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 2 }}>
            <button type="button" className="eq-btn soft" onClick={() => setCoDesignOpen(false)}>
              {tr('Cancelar', 'Cancel')}
            </button>
            <button
              type="submit"
              className="eq-btn primary"
              disabled={busy !== null || !coArchitect || !architects.includes(coArchitect)}
            >
              <Wand2 size={12} />
              {busy?.startsWith('codesign_')
                ? tr(`Co-criando com ${architectLabel(coArchitect, isEn)}…`, `Co-designing with ${architectLabel(coArchitect, isEn)}…`)
                : tr(`Co-criar com ${architectLabel(coArchitect, isEn)}`, `Co-design with ${architectLabel(coArchitect, isEn)}`)}
            </button>
          </div>
        </form>
      </Overlay>

      {/* MODAL 3: Clean New Custom Task Modal */}
      <Overlay
        open={newTaskOpen}
        onClose={() => setNewTaskOpen(false)}
        variant="modal"
        ariaLabel={tr('Nova tarefa de benchmark', 'New benchmark task')}
        style={{ maxWidth: 520 }}
      >
        <div className="st-drawer-head">
          <h3 className="st-drawer-title">{tr('Nova tarefa customizada', 'New custom benchmark task')}</h3>
          <button className="st-icon-btn" aria-label={tr('Fechar', 'Close')} onClick={() => setNewTaskOpen(false)}>
            <X size={14} />
          </button>
        </div>
        <form
          onSubmit={handleCreateTask}
          style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 12 }}
        >
          <div style={{ display: 'grid', gridTemplateColumns: '1fr 140px', gap: 8 }}>
            <div>
              <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                {tr('Nome da tarefa', 'Task name')}
              </label>
              <input
                className="eq-input"
                placeholder={tr('Ex: Migração SQL Supabase segura', 'e.g. Safe Postgres migration')}
                value={tTitle}
                onChange={(e) => setTTitle(e.target.value)}
                required
              />
            </div>
            <div>
              <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                {tr('Categoria', 'Category')}
              </label>
              <select className="eq-input" value={tCategory} onChange={(e) => setTCategory(e.target.value)}>
                <option value="coding">coding</option>
                <option value="json">json</option>
                <option value="debug">debug</option>
                <option value="refactor">refactor</option>
                <option value="review">review</option>
                <option value="writing">writing</option>
              </select>
            </div>
          </div>

          <div>
            <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
              {tr('Prompt real que você quer testar nas IAs locais', 'Real prompt to test across your models')}
            </label>
            <textarea
              className="eq-input"
              rows={4}
              placeholder={tr('Cole uma tarefa real do seu projeto…', 'Paste a real task from your project…')}
              value={tPrompt}
              onChange={(e) => setTPrompt(e.target.value)}
              required
            />
          </div>

          <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 8 }}>
            <div>
              <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                {tr('Deve conter (vírgula)', 'Must contain (comma-separated)')}
              </label>
              <input
                className="eq-input"
                placeholder="ex: SELECT, COALESCE, Math.round"
                value={tMustContain}
                onChange={(e) => setTMustContain(e.target.value)}
              />
            </div>
            <div>
              <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                {tr('Evitar (vírgula)', 'Must avoid (comma-separated)')}
              </label>
              <input
                className="eq-input"
                value={tMustNotContain}
                onChange={(e) => setTMustNotContain(e.target.value)}
              />
            </div>
          </div>

          <div style={{ display: 'grid', gridTemplateColumns: '1fr 110px 100px', gap: 8, alignItems: 'end' }}>
            <label style={{ display: 'flex', alignItems: 'center', gap: 7, fontSize: 12.5, cursor: 'pointer', paddingBottom: 6 }}>
              <input
                type="checkbox"
                checked={tRequireJson}
                onChange={(e) => setTRequireJson(e.target.checked)}
              />
              {tr('Exigir JSON válido', 'Require valid JSON')}
            </label>
            <div>
              <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                {tr('Máx. palavras', 'Max words')}
              </label>
              <input
                type="number"
                min={10}
                max={1000}
                className="eq-input mono"
                value={tMaxWords}
                onChange={(e) => setTMaxWords(e.target.value)}
              />
            </div>
            <div>
              <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                {tr('Peso (1–3)', 'Weight (1–3)')}
              </label>
              <select
                className="eq-input"
                value={tWeight}
                onChange={(e) => setTWeight(Number(e.target.value))}
              >
                <option value={1}>1× {tr('Normal', 'Normal')}</option>
                <option value={2}>2× {tr('Alta', 'High')}</option>
                <option value={3}>3× {tr('Crítica', 'Critical')}</option>
              </select>
            </div>
          </div>

          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
            <button type="button" className="eq-btn soft" onClick={() => setNewTaskOpen(false)}>
              {tr('Cancelar', 'Cancel')}
            </button>
            <button type="submit" className="eq-btn primary" disabled={busy === 'create_task'}>
              {tr('Salvar tarefa', 'Save task')}
            </button>
          </div>
        </form>
      </Overlay>
    </div>
  );
}
