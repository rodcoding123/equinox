import { useEffect, useMemo, useState } from 'react';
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
import { fetchCached, getCached, invalidateCachedPrefix, setCached } from '../cache';
import { useLocale } from '../i18n';

interface Props {
  onRefresh: () => void;
  onToast: (msg: string) => void;
}

const ROLE_OPTIONS = [
  { id: 'fullstack', label: 'Full-Stack Dev' },
  { id: 'backend', label: 'Backend / APIs' },
  { id: 'mobile', label: 'Mobile (iOS/Android/Flutter)' },
  { id: 'data', label: 'Dados / SQL / IA' },
  { id: 'devops', label: 'DevOps / Infra' },
  { id: 'product_writing', label: 'Produto / Escrita / Negócios' },
];

const STACK_OPTIONS = [
  { id: 'typescript', label: 'TypeScript / React / Next / Node' },
  { id: 'rust', label: 'Rust / Systems' },
  { id: 'python', label: 'Python / FastAPI / ML' },
  { id: 'go', label: 'Go / Cloud' },
  { id: 'php', label: 'PHP / Laravel' },
  { id: 'java', label: 'Java / Kotlin / Spring' },
  { id: 'csharp', label: 'C# / .NET' },
  { id: 'flutter', label: 'Flutter / Dart' },
  { id: 'swift', label: 'Swift / iOS' },
  { id: 'sql', label: 'SQL / PostgreSQL / Supabase' },
  { id: 'general', label: 'Geral / Escrita / Estratégia' },
];

const ARCHITECT_LABELS: Record<string, string> = {
  claude: 'Claude',
  codex: 'Codex',
  gemini: 'Gemini',
  local: 'GPU Local ($0)',
};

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

function cloudProviderBadge(kind?: string, modelId?: string): { label: string; tone: 'green' | 'blue' | 'amber' | 'gray' } {
  const k = (kind || (isCloudModelId(modelId) ? modelId!.split('/')[0] : 'local')).toLowerCase();
  if (k === 'claude') return { label: 'Claude', tone: 'amber' };
  if (k === 'codex') return { label: 'Codex', tone: 'blue' };
  if (k === 'gemini') return { label: 'Gemini', tone: 'blue' };
  return { label: 'GPU Local · $0', tone: 'green' };
}

function fmtBenchUsd(v?: number): string {
  if (!v || v <= 0) return '$0';
  if (v < 0.01) return `US$ ${v.toFixed(4)}`;
  return `US$ ${v.toFixed(3)}`;
}

function verifierLabel(v?: string): { text: string; tone: 'green' | 'blue' | 'amber' | 'gray' } | null {
  if (!v) return null;
  switch (v) {
    case 'aider_patch+node_exec':
      return { text: 'Aider Patch + Node.js', tone: 'green' };
    case 'node_exec':
      return { text: 'Node.js Sandbox', tone: 'green' };
    case 'mutation_test':
      return { text: 'Mutação (4 bugs)', tone: 'green' };
    case 'bfcl_schema':
      return { text: 'BFCL Schema Estrito', tone: 'blue' };
    case 'ifeval_strict':
      return { text: 'IFEval Estrito', tone: 'blue' };
    case 'aider_patch':
      return { text: 'Aider Patch', tone: 'amber' };
    case 'json_parse':
      return { text: 'JSON Parse', tone: 'blue' };
    default:
      return { text: 'Rubrica Estática', tone: 'gray' };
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
  const { t: tr } = useLocale();
  const [data, setData] = useState<ArenaOverview | null>(() => getCached('arena'));
  const [selectedSuite, setSelectedSuite] = useState<string>('harness_pro');
  const [selectedModels, setSelectedModels] = useState<string[]>(() => {
    const cached = getCached<ArenaOverview>('arena');
    return cached?.installed_models ?? [];
  });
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
    model: string;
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
  const [pIncludeReplay, setPIncludeReplay] = useState(true);

  // Frontier Co-Design Modal (Claude / Codex / Gemini / Local + Copy MCP prompt)
  const [coDesignOpen, setCoDesignOpen] = useState(false);
  const [coArchitect, setCoArchitect] = useState('claude');
  const [coRepoPath, setCoRepoPath] = useState('');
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
    try {
      const ov = await fetchCached('arena', () => api.arenaOverview(), {
        maxAgeMs: 25_000,
        force,
      });
      setData(ov);
      setProgress(ov.progress);
      setSelectedModels((prev) => (prev.length > 0 ? prev : ov.installed_models));
      if (!activeRunId && ov.runs[0]) {
        setActiveRunId(ov.runs[0].id);
      }
      if (!pRepoPath && ov.detected_repos?.[0]) {
        setPRepoPath(ov.detected_repos[0].path);
      }
      if (!coRepoPath && ov.detected_repos?.[0]) {
        setCoRepoPath(ov.detected_repos[0].path);
      }
      if (ov.available_architects?.length > 0 && !ov.available_architects.includes(coArchitect)) {
        setCoArchitect(ov.available_architects[0]);
      }
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao carregar Arena local.');
    }
  }

  useEffect(() => {
    loadArena(false);
  }, []);

  // Listen to dedicated real-time Arena SSE events from App.tsx (zero global re-render!)
  useEffect(() => {
    const onArenaEvent = (ev: Event) => {
      const detail = (ev as CustomEvent<{ type?: string; data?: unknown }>).detail;
      if (!detail) return;
      if (detail.type === 'arena_progress' && detail.data) {
        setProgress(detail.data as ArenaProgressState);
      } else if (detail.type === 'arena_finished' && detail.data) {
        const finished = detail.data as ArenaRunResult;
        setProgress((p) => ({ ...p, running: false, percent: 100, status_pt: finished.summary_pt }));
        setActiveRunId(finished.id);
        setInspectedCell(null);
        invalidateCachedPrefix('arena');
        loadArena(true);
        onToast(finished.summary_pt);
      } else if (detail.type === 'arena_updated') {
        invalidateCachedPrefix('arena');
        loadArena(true);
      }
    };
    window.addEventListener('equinox:arena', onArenaEvent);
    return () => window.removeEventListener('equinox:arena', onArenaEvent);
  }, []);

  function toggleModel(m: string) {
    setSelectedModels((prev) =>
      prev.includes(m) ? prev.filter((x) => x !== m) : [...prev, m]
    );
  }

  async function handleRunArena() {
    if (selectedModels.length === 0) {
      onToast('Selecione pelo menos 1 modelo Ollama instalado para testar.');
      return;
    }
    const effectiveSkip = skipTested && untestedSelected.length > 0;
    setBusy('run');
    setInspectedCell(null);
    setBlindMode(false);
    setBlindReveal(false);
    try {
      const prog = await api.arenaRun({
        suite: selectedSuite,
        models: selectedModels,
        skip_tested: effectiveSkip,
      });
      setProgress(prog);
      onToast(
        effectiveSkip && reusedSelected.length > 0
          ? `Arena incremental iniciada: ${untestedSelected.length} novo(s) + ${reusedSelected.length} reaproveitado(s).`
          : `Arena iniciada: ${selectedModels.length} modelo(s) sob a carga atual do PC.`
      );
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao iniciar Arena.');
    } finally {
      setBusy(null);
    }
  }

  async function handleCancel() {
    try {
      await api.arenaCancel();
      onToast('Cancelando Arena após a tarefa atual…');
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
        repo_path: pRepoPath.trim() ? pRepoPath.trim() : null,
        include_replay: pIncludeReplay,
      });
      setProfileOpen(false);
      setSelectedSuite('personal');
      invalidateCachedPrefix('arena');
      await loadArena(true);
      onToast(r.message);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao personalizar suite.');
    } finally {
      setBusy(null);
    }
  }

  async function handleCoDesignSubmit(e: React.FormEvent) {
    e.preventDefault();
    setBusy(`codesign_${coArchitect}`);
    try {
      const r = await api.arenaCoDesign({
        architect: coArchitect,
        repo_path: coRepoPath.trim() ? coRepoPath.trim() : null,
        focus_note: coFocusNote.trim() ? coFocusNote.trim() : null,
        language: coLang,
      });
      setCoDesignOpen(false);
      setSelectedSuite('personal');
      invalidateCachedPrefix('arena');
      await loadArena(true);
      onToast(r.message);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro na co-criação com IA.');
    } finally {
      setBusy(null);
    }
  }

  async function handleCopyMcpPrompt() {
    const repoHint = coRepoPath.trim() ? ` (repo: ${coRepoPath.trim()})` : '';
    const focusHint = coFocusNote.trim() ? ` Foco extra: ${coFocusNote.trim()}.` : '';
    const prompt =
      `Usando o que você já sabe sobre meu projeto${repoHint}, meu estilo de código e as tarefas que fizemos juntos, chame a tool MCP \`equinox_arena_curate\` para criar 5 desafios realistas e verificáveis na minha Arena local (suite="personal") e em seguida rode \`equinox_arena_run(suite="personal", wait=true)\` para comparar meus modelos locais na GPU e me recomendar o melhor.${focusHint}`;
    try {
      await navigator.clipboard.writeText(prompt);
      setMcpCopied(true);
      onToast('Prompt MCP copiado! Cole no seu chat ativo do Claude, Codex ou Antigravity.');
      setTimeout(() => setMcpCopied(false), 2600);
    } catch {
      onToast('Não foi possível copiar para a área de transferência.');
    }
  }

  async function handleJudgeRun(provider: string) {
    if (!activeRun) return;
    setBusy(`judge_${provider}`);
    try {
      const updated = await api.arenaJudgeRun(activeRun.id, provider);
      setJudgePickerOpen(false);
      if (data) {
        const next: ArenaOverview = {
          ...data,
          runs: data.runs.map((r) => (r.id === updated.id ? updated : r)),
        };
        setData(next);
        setCached('arena', next);
      }
      invalidateCachedPrefix('arena');
      onToast(`Avaliação semântica concluída por ${ARCHITECT_LABELS[provider] ?? provider}!`);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao executar Juiz IA.');
    } finally {
      setBusy(null);
    }
  }

  async function handleBlindVote(taskId: string, winnerModel: string) {
    if (!activeRun) return;
    setBusy(`vote_${taskId}`);
    try {
      const updated = await api.arenaBlindVote(activeRun.id, taskId, winnerModel);
      if (data) {
        const next: ArenaOverview = {
          ...data,
          runs: data.runs.map((r) => (r.id === updated.id ? updated : r)),
        };
        setData(next);
        setCached('arena', next);
      }
      invalidateCachedPrefix('arena');
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao registrar voto cego.');
    } finally {
      setBusy(null);
    }
  }

  async function handleInstallRival(modelId: string, name: string) {
    setBusy(`rival_${modelId}`);
    try {
      await api.setupInstallModel(modelId);
      invalidateCachedPrefix('setup:');
      invalidateCachedPrefix('models:');
      invalidateCachedPrefix('arena');
      onToast(`Baixando rival ${name} em segundo plano — acompanhe na barra superior!`);
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao iniciar download do rival.');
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
      onToast('Tarefa customizada salva na sua Arena!');
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao salvar tarefa.');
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
      if (data) {
        const next = {
          ...data,
          tasks: data.tasks.map((x) => (x.id === task.id ? updated : x)),
        };
        setData(next);
        setCached('arena', next);
      }
      invalidateCachedPrefix('arena');
      await loadArena(true);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao atualizar tarefa.');
    }
  }

  async function handleDeleteTask(id: string) {
    try {
      await api.arenaDeleteTask(id);
      invalidateCachedPrefix('arena');
      await loadArena(true);
      onToast('Tarefa removida.');
    } catch (err) {
      onToast(err instanceof Error ? err.message : tr('Erro ao remover tarefa.', 'Failed to delete task.'));
    }
  }

  async function handleActivateWinner(model: string) {
    setBusy(`act_${model}`);
    try {
      await api.setupInstallModel(model);
      invalidateCachedPrefix('models:');
      invalidateCachedPrefix('setup:');
      onToast(`${model} ativado como sua IA local principal!`);
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao ativar modelo.');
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

  const testedInSuiteSet = useMemo(() => {
    const arr = data?.tested_by_suite?.[selectedSuite] ?? [];
    return new Set(arr.map((m) => m.toLowerCase()));
  }, [data, selectedSuite]);

  const untestedSelected = useMemo(
    () => selectedModels.filter((m) => !testedInSuiteSet.has(m.toLowerCase())),
    [selectedModels, testedInSuiteSet]
  );
  const reusedSelected = useMemo(
    () => selectedModels.filter((m) => testedInSuiteSet.has(m.toLowerCase())),
    [selectedModels, testedInSuiteSet]
  );

  // Per-model multi-run history on activeRun.suite (only fresh executions, newest first)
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
          loadLabel: ctx?.label_pt || 'Sem telemetria de carga',
          loadLevel: ctx?.load_level || 'calm',
        };
        const arr = (map[mr.model] = map[mr.model] || []);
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

  // Blind A/B summary tally
  const blindTally = useMemo(() => {
    if (!activeRun) return { totalVotes: 0, counts: {} as Record<string, number>, ties: 0 };
    const votes = activeRun.blind_votes || {};
    const counts: Record<string, number> = {};
    let ties = 0;
    let totalVotes = 0;
    for (const v of Object.values(votes)) {
      if (!v) continue;
      totalVotes += 1;
      if (v === 'tie') ties += 1;
      else counts[v] = (counts[v] || 0) + 1;
    }
    return { totalVotes, counts, ties };
  }, [activeRun]);

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
      {/* 1. 1-Click Benchmark Launcher Card */}
      <div className="st-panel">
        <div className="st-row" style={{ alignItems: 'flex-start', gap: 12, flexWrap: 'wrap' }}>
          <div style={{ flex: 1, minWidth: 230 }}>
            <div className="st-row-title" style={{ display: 'flex', alignItems: 'center', gap: 7, flexWrap: 'wrap' }}>
              <FlaskConical size={14} />
              <span>Arena Local — Benchmark Customizado ($0)</span>
              {data?.current_system_context && (
                <span
                  className={`eq-pill ${loadTone(data.current_system_context.load_level)}`}
                  style={{ fontSize: 10.5, fontWeight: 500 }}
                  title="Carga real do seu sistema agora (gravada em cada modelo testado)"
                >
                  {data.current_system_context.label_pt}
                </span>
              )}
            </div>
            <div className="st-row-sub" style={{ marginTop: 2 }}>
              Duelo justo na sua GPU usando o DNA real do seu repositório, replay das suas tarefas ou co-criado com seu Claude, Codex e Gemini.
            </div>
          </div>

          <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
            <button
              className="eq-btn soft sm"
              disabled={progress.running}
              onClick={() => setProfileOpen(true)}
              title="Wizard de 10s: escolhe seu perfil, stack, repositório real e replay de tarefas"
            >
              <SlidersHorizontal size={12} /> Personalizar
            </button>
            <button
              className="eq-btn soft sm"
              disabled={progress.running}
              onClick={() => setCoDesignOpen(true)}
              title="Peça ao Claude, Codex, Gemini ou GPU Local para desenhar 5 desafios sob medida (ou copie o prompt MCP)"
            >
              <Wand2 size={12} /> Co-criar com IA
            </button>
            <button
              className="eq-btn soft sm"
              disabled={progress.running}
              onClick={() => setNewTaskOpen(true)}
            >
              <Plus size={12} /> Nova tarefa
            </button>
            {progress.running ? (
              <button className="eq-btn soft sm" style={{ color: 'var(--eq-red)' }} onClick={handleCancel}>
                <Square size={11} /> Cancelar
              </button>
            ) : (
              <button
                className="eq-btn primary sm"
                disabled={busy === 'run' || selectedModels.length === 0}
                onClick={handleRunArena}
                title={
                  skipTested && untestedSelected.length > 0 && reusedSelected.length > 0
                    ? `Testa só os ${untestedSelected.length} novos e junta os ${reusedSelected.length} já testados no mesmo pódio`
                    : skipTested && untestedSelected.length === 0
                      ? 'Todos os selecionados já foram testados nesta suite — clique para re-testar sob a carga atual do PC'
                      : 'Testa todos os modelos selecionados sob a carga atual do PC'
                }
              >
                <Play size={12} />{' '}
                {skipTested && untestedSelected.length > 0 && reusedSelected.length > 0
                  ? `Rodar novos (${untestedSelected.length})`
                  : skipTested && untestedSelected.length === 0 && selectedModels.length > 0
                    ? `Re-testar (${selectedModels.length})`
                    : `Rodar Arena (${selectedModels.length})`}
              </button>
            )}
          </div>
        </div>

        {/* Model Selector Chips (Local GPU + Connected Cloud Providers) */}
        <div style={{ padding: '10px 16px', borderTop: '1px solid var(--eq-line)', background: 'var(--eq-canvas)' }}>
          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', marginBottom: 6, gap: 8, flexWrap: 'wrap' }}>
            <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--eq-ink-2)' }}>
              GPU Local · $0 ({selectedModels.filter((m) => !isCloudModelId(m)).length}/{installedModels.length} · total {selectedModels.length} selecionado(s)
              {reusedSelected.length > 0 ? ` · ${reusedSelected.length} já testado(s)` : ''})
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
                title="Pula modelos (locais ou nuvem) que já têm nota nesta suite exata e os une no mesmo pódio — poupa GPU e cota semanal!"
              >
                <input
                  type="checkbox"
                  checked={skipTested}
                  disabled={progress.running}
                  onChange={(e) => setSkipTested(e.target.checked)}
                />
                Pular já testados
              </label>
              {installedModels.length > 1 && (
                <button
                  className="eq-btn ghost sm"
                  style={{ padding: '1px 6px', fontSize: 11 }}
                  onClick={() => {
                    const cloudKept = selectedModels.filter((m) => isCloudModelId(m));
                    const localPicked = selectedModels.filter((m) => !isCloudModelId(m));
                    setSelectedModels(
                      localPicked.length === installedModels.length
                        ? cloudKept
                        : [...installedModels, ...cloudKept]
                    );
                  }}
                >
                  {selectedModels.filter((m) => !isCloudModelId(m)).length === installedModels.length
                    ? tr('Limpar locais', 'Clear local')
                    : tr('Todos locais', 'All local')}
                </button>
              )}
            </div>
          </div>
          {installedModels.length === 0 ? (
            <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
              Nenhum modelo Ollama detectado — baixe 1 ou mais na aba <strong>Catálogo &amp; Perfil</strong> ou selecione seus provedores na nuvem abaixo.
            </div>
          ) : (
            <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
              {installedModels.map((m) => {
                const picked = selectedModels.includes(m);
                const isActive = data?.active_model === m;
                const alreadyTested = testedInSuiteSet.has(m.toLowerCase());
                return (
                  <button
                    key={m}
                    type="button"
                    disabled={progress.running}
                    className={`eq-btn sm ${picked ? 'primary' : 'soft'}`}
                    style={{ fontSize: 11.5, padding: '4px 10px' }}
                    onClick={() => toggleModel(m)}
                    title={alreadyTested ? 'Já testado nesta suite (reaproveitado automaticamente se "Pular já testados" estiver ativo)' : 'Ainda não testado nesta suite'}
                  >
                    {picked && <Check size={11} />}
                    <span className="mono">{m}</span>
                    {alreadyTested && <span style={{ opacity: 0.78, fontSize: 10 }}>· ✓</span>}
                    {isActive && <span style={{ opacity: 0.7, fontSize: 10 }}>· ativo</span>}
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
                  Provedores Conectados na Nuvem (sua assinatura · 0 chaves extras)
                </span>
                <span style={{ fontSize: 10.5, color: 'var(--eq-ink-3)' }}>
                  Modo ultra-enxuto: sem MCP, sem salvar sessão (~600 tok no Claude)
                </span>
              </div>
              <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap', alignItems: 'center' }}>
                {(data?.connected_cloud_models ?? []).map((cm) => {
                  const picked = selectedModels.includes(cm.id);
                  const alreadyTested = testedInSuiteSet.has(cm.id.toLowerCase());
                  return (
                    <button
                      key={cm.id}
                      type="button"
                      disabled={progress.running || !cm.installed}
                      className={`eq-btn sm ${picked ? 'primary' : 'soft'}`}
                      style={{
                        fontSize: 11.5,
                        padding: '4px 10px',
                        opacity: cm.installed ? 1 : 0.45,
                      }}
                      onClick={() => cm.installed && toggleModel(cm.id)}
                      title={cm.installed ? `${cm.id} — ${cm.note_pt}` : cm.note_pt}
                    >
                      {picked && <Check size={11} />}
                      <span>{cm.display_label}</span>
                      {alreadyTested && <span style={{ opacity: 0.78, fontSize: 10 }}>· ✓</span>}
                      {!cm.installed && <span style={{ opacity: 0.75, fontSize: 10 }}>· CLI ausente</span>}
                    </button>
                  );
                })}
                {/* Render any custom cloud targets added by the user */}
                {selectedModels
                  .filter(
                    (id) =>
                      isCloudModelId(id) &&
                      !(data?.connected_cloud_models ?? []).some((c) => c.id === id)
                  )
                  .map((customId) => (
                    <button
                      key={customId}
                      type="button"
                      disabled={progress.running}
                      className="eq-btn sm primary"
                      style={{ fontSize: 11.5, padding: '4px 10px' }}
                      onClick={() => toggleModel(customId)}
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
                      onToast('Use o formato claude/<modelo>, codex/<modelo>[:low|high] ou gemini/<modelo>.');
                      return;
                    }
                    if (!selectedModels.includes(v)) {
                      setSelectedModels((prev) => [...prev, v]);
                    }
                    setCustomCloudInput('');
                  }}
                  style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}
                >
                  <input
                    className="eq-input mono"
                    style={{ width: 178, fontSize: 11, padding: '3px 8px' }}
                    placeholder="+ claude/sonnet ou codex/o4-mini"
                    value={customCloudInput}
                    disabled={progress.running}
                    onChange={(e) => setCustomCloudInput(e.target.value)}
                  />
                  {customCloudInput.trim().length > 0 && (
                    <button type="submit" className="eq-btn soft sm" style={{ padding: '3px 7px', fontSize: 11 }}>
                      Add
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
                Baixe 1 rival que cabe 100% na sua GPU para comparar lado a lado:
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
                      <div style={{ fontSize: 10.5, color: 'var(--eq-ink-3)' }}>
                        {rv.size_gb.toFixed(1)} GB · {rv.fit_label}
                      </div>
                    </div>
                    <button
                      type="button"
                      className="eq-btn soft sm"
                      style={{ padding: '3px 8px', fontSize: 11 }}
                      disabled={busy === `rival_${rv.id}`}
                      onClick={() => handleInstallRival(rv.id, rv.name)}
                    >
                      <Download size={11} /> {busy === `rival_${rv.id}` ? 'Baixando…' : 'Baixar'}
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
                {s.label_pt}{' '}
                <span style={{ opacity: 0.65, fontSize: 10.5 }}>({s.task_count})</span>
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
              <strong>Régua Unificada Equinox (Arena · Work Orders · Saúde):</strong> 50% Corretude Verificada · 25% Formato/Schema · 15% Edge-Cases/Retrabalho · 10% Velocidade
            </span>
            {data?.node_runtime_available ? (
              <span className="eq-pill green" style={{ fontSize: 10, padding: '1px 7px' }}>
                Execução real Node.js ativa
              </span>
            ) : (
              <span className="eq-pill amber" style={{ fontSize: 10, padding: '1px 7px' }}>
                Modo estático (instale Node.js p/ sandbox)
              </span>
            )}
          </div>
        </div>

        {/* Live Progress Strip (ONLY while running) */}
        {progress.running && (
          <div style={{ padding: '12px 16px', borderTop: '1px solid var(--eq-line)', background: 'rgba(0, 102, 255, 0.04)' }}>
            <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', fontSize: 12, fontWeight: 600, marginBottom: 6 }}>
              <span>{progress.status_pt}</span>
              <span className="mono" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                {progress.last_tps != null && (
                  <span style={{ color: '#15803d' }}>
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
                <Trophy size={14} color="#15803d" />
                <span>{activeRun.suite_label_pt}</span>
                <span className="eq-pill green">{activeRun.duration_secs}s</span>
                {activeRun.system_context && (
                  <span className={`eq-pill ${loadTone(activeRun.system_context.load_level)}`} style={{ fontSize: 10.5 }}>
                    {activeRun.system_context.label_pt}
                  </span>
                )}
                {(activeRun.reused_models_count ?? 0) > 0 && (
                  <span className="eq-pill gray" style={{ fontSize: 10.5 }}>
                    +{activeRun.reused_models_count} reaproveitado(s)
                  </span>
                )}
                <span style={{ fontSize: 11.5, fontWeight: 400, color: 'var(--eq-ink-2)' }}>
                  {fmtTime(activeRun.created_at)}
                </span>
              </div>
              <div className="st-row-sub" style={{ marginTop: 2, color: 'var(--eq-ink)' }}>
                {blindMode && !blindReveal
                  ? 'Modo Cego ativo — nomes ocultos até você votar ou revelar.'
                  : activeRun.summary_pt}
              </div>
            </div>

            <div style={{ display: 'flex', gap: 6, flexShrink: 0, alignItems: 'center', flexWrap: 'wrap' }}>
              {activeRun.results.length >= 2 && (
                <button
                  type="button"
                  className={`eq-btn sm ${blindMode ? 'primary' : 'soft'}`}
                  onClick={() => {
                    setBlindMode((v) => !v);
                    setBlindReveal(false);
                    setInspectedCell(null);
                  }}
                  title="Esconde os nomes dos modelos e mostra respostas lado a lado (A vs B) para voto humano imparcial"
                >
                  {blindMode ? <Eye size={12} /> : <EyeOff size={12} />}
                  {blindMode ? 'Ver Pódio' : 'Modo Cego (A vs B)'}
                </button>
              )}

              <button
                type="button"
                className={`eq-btn sm ${judgePickerOpen ? 'primary' : 'soft'}`}
                disabled={busy?.startsWith('judge_')}
                onClick={() => setJudgePickerOpen((v) => !v)}
                title="Peça ao Claude, Codex, Gemini ou GPU Local para julgar semanticamente as respostas"
              >
                <Scale size={12} />
                {busy?.startsWith('judge_') ? 'Julgando…' : activeRun.judge_verdict ? 'Re-julgar IA' : 'Juiz IA'}
              </button>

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
                      {r.suite_label_pt} · {fmtTime(r.created_at)}
                      {r.system_context ? ` · ${r.system_context.label_pt.split(' · ')[0]}` : ''} ({r.winner_model || '—'})
                    </option>
                  ))}
                </select>
              )}

              {!blindMode &&
                activeRun.winner_model &&
                !isCloudModelId(activeRun.winner_model) &&
                activeRun.winner_model !== data?.active_model && (
                  <button
                    className="eq-btn primary sm"
                    disabled={busy === `act_${activeRun.winner_model}`}
                    onClick={() => handleActivateWinner(activeRun.winner_model!)}
                  >
                    Ativar vencedor
                  </button>
                )}
            </div>
          </div>

          {/* Inline Cross-Provider Judge Picker Strip (only when toggled) */}
          {judgePickerOpen && (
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
                Escolha qual IA vai ler e dar nota semântica (0–100) para cada resposta desta rodada:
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
                    {busy === `judge_${arch}` ? 'Avaliando…' : ARCHITECT_LABELS[arch] ?? arch}
                  </button>
                ))}
              </div>
            </div>
          )}

          {/* Semantic Judge Verdict Banner (when present and not hidden in blind mode) */}
          {activeRun.judge_verdict && (!blindMode || blindReveal) && (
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
                Juiz: {ARCHITECT_LABELS[activeRun.judge_verdict.judge_provider] ?? activeRun.judge_verdict.judge_provider}
              </span>
              <div style={{ fontSize: 12.5, color: 'var(--eq-ink)', lineHeight: 1.45 }}>
                {activeRun.judge_verdict.summary_pt}
              </div>
            </div>
          )}

          {/* BLIND A/B HUMAN DUEL VIEW */}
          {blindMode && activeRun.results.length >= 2 ? (
            <div style={{ padding: '14px 16px', borderTop: '1px solid var(--eq-line)', display: 'flex', flexDirection: 'column', gap: 14 }}>
              <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', flexWrap: 'wrap', gap: 8 }}>
                <div style={{ fontSize: 12, color: 'var(--eq-ink-2)' }}>
                  <strong>Duelo Cego Imparcial:</strong> leia Modelo A vs Modelo B em cada tarefa e vote no que realmente te entrega melhor resultado ({blindTally.totalVotes}/{activeRun.results[0].tasks.length} votadas).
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

              {blindReveal && blindTally.totalVotes > 0 && (
                <div
                  style={{
                    padding: '10px 12px',
                    borderRadius: 10,
                    background: 'var(--eq-green-bg)',
                    border: '1px solid rgba(21, 128, 61, 0.2)',
                    display: 'flex',
                    alignItems: 'center',
                    gap: 12,
                    flexWrap: 'wrap',
                    fontSize: 12.5,
                  }}
                >
                  <strong>Placar Cego Revelado:</strong>
                  {activeRun.results.slice(0, 2).map((mr) => (
                    <span key={mr.model} className="eq-pill green mono">
                      {mr.model}: {blindTally.counts[mr.model] || 0} vitória(s)
                    </span>
                  ))}
                  {blindTally.ties > 0 && <span className="eq-pill gray">Empates: {blindTally.ties}</span>}
                </div>
              )}

              {activeRun.results[0].tasks.map((tRef, idx) => {
                const m0 = activeRun.results[0];
                const m1 = activeRun.results[1];
                const flipped = isFlippedPair(activeRun.id, tRef.task_id);
                const leftModel = flipped ? m1 : m0;
                const rightModel = flipped ? m0 : m1;
                const leftTask = leftModel.tasks[idx];
                const rightTask = rightModel.tasks[idx];
                const currentVote = activeRun.blind_votes?.[tRef.task_id];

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
                          disabled={busy === `vote_${tRef.task_id}`}
                          className={`eq-btn sm ${currentVote === leftModel.model ? 'primary' : 'soft'}`}
                          onClick={() => handleBlindVote(tRef.task_id, leftModel.model)}
                        >
                          {blindReveal ? leftModel.model : 'Modelo A'} melhor
                        </button>
                        <button
                          type="button"
                          disabled={busy === `vote_${tRef.task_id}`}
                          className={`eq-btn sm ${currentVote === 'tie' ? 'primary' : 'soft'}`}
                          onClick={() => handleBlindVote(tRef.task_id, 'tie')}
                        >
                          Empate
                        </button>
                        <button
                          type="button"
                          disabled={busy === `vote_${tRef.task_id}`}
                          className={`eq-btn sm ${currentVote === rightModel.model ? 'primary' : 'soft'}`}
                          onClick={() => handleBlindVote(tRef.task_id, rightModel.model)}
                        >
                          {blindReveal ? rightModel.model : 'Modelo B'} melhor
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
                        { label: 'Modelo A', mr: leftModel, outcome: leftTask },
                        { label: 'Modelo B', mr: rightModel, outcome: rightTask },
                      ].map((side) => {
                        const isVoted = currentVote === side.mr.model;
                        return (
                          <div
                            key={side.label}
                            style={{
                              padding: 10,
                              borderRadius: 8,
                              background: 'var(--eq-surface)',
                              border: isVoted ? '1.5px solid #15803d' : '1px solid var(--eq-line)',
                            }}
                          >
                            <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginBottom: 6 }}>
                              <span style={{ fontSize: 12, fontWeight: 600 }} className={blindReveal ? 'mono' : ''}>
                                {blindReveal ? `${side.label} → ${side.mr.model}` : side.label}
                              </span>
                              {side.outcome && (
                                <span style={{ fontSize: 11, color: 'var(--eq-ink-3)', fontVariantNumeric: 'tabular-nums' }}>
                                  {(side.outcome.duration_ms / 1000).toFixed(1)}s · {side.outcome.tokens_per_sec.toFixed(0)} t/s
                                </span>
                              )}
                            </div>
                            <pre className="eq-code-box" style={{ maxHeight: 165, overflow: 'auto', margin: 0, fontSize: 11.5 }}>
                              {side.outcome?.error || side.outcome?.output_preview || '(vazio)'}
                            </pre>
                          </div>
                        );
                      })}
                    </div>
                  </div>
                );
              })}
            </div>
          ) : (
            <>
              {/* Local vs Cloud Head-to-Head Summary Banner (only when both Local & Cloud ran together!) */}
              {(() => {
                const bestLocal = activeRun.results.find((r) => !isCloudModelId(r.model));
                const bestCloud = activeRun.results.find((r) => isCloudModelId(r.model));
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
                      <strong>Local vs Nuvem:</strong>{' '}
                      <span className="mono">{bestLocal.model}</span> ($0) atingiu{' '}
                      <strong>{parityPct}%</strong> da nota de{' '}
                      <span className="mono">{bestCloud.model}</span> ({fmtBenchUsd(bestCloud.est_cost_usd)} equiv · {bestCloud.avg_latency_secs.toFixed(1)}s)
                      {localWinsTasks > 0 ? ` — ${localWinsTasks}/${bestLocal.tasks.length} tarefa(s) resolvidas de graça na GPU!` : '.'}
                    </span>
                  </div>
                );
              })()}

              {/* Ranked Podium Rows */}
              {activeRun.results.map((mr) => {
                const isCloud = isCloudModelId(mr.model) || (mr.provider_kind != null && mr.provider_kind !== 'local');
                const provBadge = cloudProviderBadge(mr.provider_kind, mr.model);
                const jScore = activeRun.judge_verdict?.model_scores?.[mr.model];
                const jNote = activeRun.judge_verdict?.model_notes?.[mr.model];
                const bWins = blindTally.counts[mr.model] || 0;
                const mCtx = isCloud ? null : (mr.system_context ?? activeRun.system_context ?? null);
                const hist = historyByModel[mr.model] ?? [];
                const histOpen = expandedHistoryModel === mr.model;
                const minTps = hist.length > 1 ? Math.min(...hist.map((h) => h.tps)) : 0;
                const maxTps = hist.length > 1 ? Math.max(...hist.map((h) => h.tps)) : 0;

                return (
                  <div key={mr.model} style={{ borderBottom: '1px solid var(--eq-line)' }}>
                    <div className="st-row" style={{ alignItems: 'center', borderBottom: 'none' }}>
                      <div style={{ display: 'flex', alignItems: 'center', gap: 10, minWidth: 0, flex: 1 }}>
                        <span className={`eq-pill ${mr.rank === 1 ? 'green' : 'gray'}`}>#{mr.rank}</span>
                        <div style={{ minWidth: 0 }}>
                          <div className="st-row-title mono" style={{ fontSize: 13, display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                            <span>{mr.model}</span>
                            <span className={`eq-pill ${provBadge.tone}`} style={{ fontFamily: 'inherit', fontSize: 10 }}>
                              {isCloud
                                ? `${provBadge.label} · ${fmtBenchUsd(mr.est_cost_usd)}`
                                : provBadge.label}
                            </span>
                            {isCloud && mr.resolved_model && mr.resolved_model !== mr.model && (
                              <span style={{ fontSize: 10.5, fontWeight: 400, color: 'var(--eq-ink-3)' }}>
                                ({mr.resolved_model})
                              </span>
                            )}
                            {!isCloud && mr.model === data?.active_model && (
                              <span className="eq-pill green" style={{ fontFamily: 'inherit' }}>
                                Ativo
                              </span>
                            )}
                            {mr.reused_from_run_id && (
                              <span
                                className="eq-pill gray"
                                style={{ fontFamily: 'inherit', fontSize: 10 }}
                                title={`Nota reaproveitada da rodada ${mr.reused_from_run_id} (${fmtTime(mr.tested_at)})`}
                              >
                                Reaproveitado{mr.tested_at ? ` · ${fmtTime(mr.tested_at)}` : ''}
                              </span>
                            )}
                            {activeRun.rubric_version === 'v2_unified_50_25_15_10' && mr.tasks.length > 0 && (
                              <span
                                className={`eq-pill ${scoreTone(mr.strict_pass_rate_pct ?? 0)}`}
                                style={{ fontFamily: 'inherit', fontSize: 10.5 }}
                                title="Taxa estrita pass@1 (só conta como aprovado se Corretude >= 80 e Formato >= 70)"
                              >
                                pass@1: {mr.strict_pass_count ?? 0}/{mr.tasks.length} ({Math.round(mr.strict_pass_rate_pct ?? 0)}%)
                              </span>
                            )}
                            {jScore != null && (
                              <span className="eq-pill blue" style={{ fontFamily: 'inherit' }}>
                                Juiz: {Math.round(jScore)}/100
                              </span>
                            )}
                            {bWins > 0 && (
                              <span className="eq-pill amber" style={{ fontFamily: 'inherit' }}>
                                Cego: {bWins}v
                              </span>
                            )}
                            {hist.length > 1 && (
                              <button
                                type="button"
                                className="eq-pill blue"
                                style={{ fontFamily: 'inherit', fontSize: 10, cursor: 'pointer', border: 'none' }}
                                onClick={() => setExpandedHistoryModel(histOpen ? null : mr.model)}
                                title="Ver histórico de velocidade e carga do PC em múltiplas rodadas"
                              >
                                {hist.length} rodadas ({minTps.toFixed(0)}–{maxTps.toFixed(0)} t/s)
                              </button>
                            )}
                          </div>
                          <div className="st-row-sub" style={{ fontVariantNumeric: 'tabular-nums' }}>
                            {activeRun.rubric_version === 'v2_unified_50_25_15_10' ? (
                              <>
                                Corretude <strong>{Math.round(mr.correctness_avg ?? 0)}%</strong> · Formato {Math.round(mr.compliance_avg ?? 0)}% · Edge {Math.round(mr.resilience_avg ?? 0)}% · {mr.speed_avg_tps.toFixed(0)} tok/s · {mr.avg_latency_secs.toFixed(1)}s médios
                              </>
                            ) : (
                              <>
                                Qualidade {mr.quality_avg.toFixed(0)}/100 · {mr.checks_passed}/{mr.checks_total} checks ({mr.pass_rate_pct.toFixed(0)}%) · {mr.speed_avg_tps.toFixed(0)} tok/s · {mr.avg_latency_secs.toFixed(1)}s médios
                              </>
                            )}
                          </div>
                          {mCtx && (
                            <div style={{ fontSize: 11, color: 'var(--eq-ink-3)', marginTop: 2, display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                              <span className={`eq-pill ${loadTone(mCtx.load_level)}`} style={{ fontSize: 9.5, padding: '0px 6px' }}>
                                {mCtx.label_pt}
                              </span>
                              {mCtx.vram_used_gb != null && mCtx.vram_total_gb != null && (
                                <span className="mono" style={{ fontSize: 10.5 }}>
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
                        {!isCloud && mr.model !== data?.active_model && (
                          <button
                            className="eq-btn soft sm"
                            disabled={busy === `act_${mr.model}`}
                            onClick={() => handleActivateWinner(mr.model)}
                          >
                            Usar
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
                        <div style={{ fontSize: 10.5, fontWeight: 600, color: 'var(--eq-ink-3)', textTransform: 'uppercase', letterSpacing: '0.03em', marginBottom: 6 }}>
                          Histórico de {mr.model} em "{activeRun.suite_label_pt}" sob diferentes cargas do PC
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
                              <span className={`eq-pill ${loadTone(h.loadLevel)}`} style={{ fontSize: 10 }}>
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
              {activeRun.results[0]?.tasks.length > 0 && (
                <div style={{ padding: '12px 16px', borderTop: '1px solid var(--eq-line)', overflowX: 'auto' }}>
                  <div style={{ fontSize: 11, fontWeight: 600, color: 'var(--eq-ink-3)', textTransform: 'uppercase', letterSpacing: '0.03em', marginBottom: 8 }}>
                    Matriz Tarefa × Modelo (clique em qualquer nota para ver a resposta e as checagens)
                  </div>
                  <table style={{ width: '100%', borderCollapse: 'collapse', fontSize: 12 }}>
                    <thead>
                      <tr style={{ borderBottom: '1px solid var(--eq-line)', textAlign: 'left', color: 'var(--eq-ink-3)' }}>
                        <th style={{ padding: '6px 8px 6px 0', fontWeight: 600 }}>Tarefa</th>
                        {activeRun.results.map((mr) => (
                          <th key={mr.model} className="mono" style={{ padding: '6px 8px', fontWeight: 600, fontSize: 11.5 }}>
                            {mr.model}
                          </th>
                        ))}
                      </tr>
                    </thead>
                    <tbody>
                      {activeRun.results[0].tasks.map((tRef, idx) => (
                        <tr key={tRef.task_id} style={{ borderBottom: '1px solid rgba(0,0,0,0.045)' }}>
                          <td style={{ padding: '7px 8px 7px 0', color: 'var(--eq-ink)' }}>
                            <div style={{ fontWeight: 500 }}>{tRef.task_title}</div>
                            <div style={{ fontSize: 10.5, color: 'var(--eq-ink-3)' }}>{tRef.category}</div>
                          </td>
                          {activeRun.results.map((mr) => {
                            const cell = mr.tasks[idx];
                            if (!cell) return <td key={mr.model} style={{ padding: '7px 8px' }}>—</td>;
                            const selected =
                              inspectedCell?.model === mr.model &&
                              inspectedCell?.outcome.task_id === cell.task_id;
                            return (
                              <td key={mr.model} style={{ padding: '7px 8px' }}>
                                <button
                                  type="button"
                                  className={`eq-pill ${scoreTone(cell.total_score)}`}
                                  style={{
                                    cursor: 'pointer',
                                    border: selected ? '1.5px solid #111111' : '1px solid transparent',
                                    fontVariantNumeric: 'tabular-nums',
                                  }}
                                  onClick={() => setInspectedCell({ model: mr.model, outcome: cell })}
                                >
                                  {activeRun.rubric_version === 'v2_unified_50_25_15_10'
                                    ? `${cell.strict_passed ? '✓' : '✗'} ${cell.total_score} · ${cell.tokens_per_sec.toFixed(0)} t/s`
                                    : `${cell.total_score} · ${cell.tokens_per_sec.toFixed(0)} t/s`}
                                </button>
                              </td>
                            );
                          })}
                        </tr>
                      ))}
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
                          <span>— {inspectedCell.outcome.task_title}</span>
                          {(() => {
                            const vb = verifierLabel(inspectedCell.outcome.verified_by);
                            return vb ? (
                              <span className={`eq-pill ${vb.tone}`} style={{ fontSize: 10 }}>
                                {vb.text}
                              </span>
                            ) : null;
                          })()}
                          <span style={{ fontWeight: 400, color: 'var(--eq-ink-3)' }}>
                            {inspectedCell.outcome.tokens_per_sec} tok/s · {(inspectedCell.outcome.duration_ms / 1000).toFixed(1)}s
                          </span>
                        </div>
                        <button className="st-icon-btn" onClick={() => setInspectedCell(null)}>
                          <X size={13} />
                        </button>
                      </div>

                      {inspectedCell.outcome.verified_by && (
                        <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap', marginBottom: 8, fontSize: 11, fontVariantNumeric: 'tabular-nums' }}>
                          <span className={`eq-pill ${scoreTone(inspectedCell.outcome.correctness_score ?? 0)}`}>
                            Corretude (50%): {inspectedCell.outcome.correctness_score ?? 0}
                          </span>
                          <span className={`eq-pill ${scoreTone(inspectedCell.outcome.compliance_score ?? 0)}`}>
                            Formato (25%): {inspectedCell.outcome.compliance_score ?? 0}
                          </span>
                          <span className={`eq-pill ${scoreTone(inspectedCell.outcome.resilience_score ?? 0)}`}>
                            Edge-Cases (15%): {inspectedCell.outcome.resilience_score ?? 0}
                          </span>
                          <span className="eq-pill gray">
                            Eficiência (10%): {inspectedCell.outcome.efficiency_score ?? 0}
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
                          {inspectedCell.outcome.output_preview || '(vazio)'}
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
            Tarefas nesta suite ({suiteTasks.filter((t) => t.enabled).length} ativas de {suiteTasks.length})
          </div>
          {selectedSuite === 'personal' && suiteTasks.length === 0 && (
            <div style={{ display: 'flex', gap: 6 }}>
              <button className="eq-btn soft sm" onClick={() => setProfileOpen(true)}>
                <SlidersHorizontal size={12} /> Personalizar em 10s
              </button>
              <button className="eq-btn primary sm" onClick={() => setCoDesignOpen(true)}>
                <Wand2 size={12} /> Co-criar com IA
              </button>
            </div>
          )}
        </div>

        {suiteTasks.length === 0 ? (
          <div className="eq-empty" style={{ padding: 22 }}>
            {selectedSuite === 'personal'
              ? 'Clique em "Personalizar" (DNA do Repo + Perfil) ou "Co-criar com IA" (Claude/Codex/Gemini) para gerar tarefas sob medida.'
              : 'Nenhuma tarefa customizada ainda — clique em "+ Nova tarefa" para testar seus próprios prompts.'}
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
                      <span className="eq-pill gray" style={{ fontSize: 10 }}>{t.category}</span>
                      {badge && (
                        <span className={`eq-pill ${badge.tone}`} style={{ fontSize: 10 }}>
                          {badge.label}
                        </span>
                      )}
                      {t.require_json && <span className="eq-pill blue" style={{ fontSize: 10 }}>JSON</span>}
                      {t.max_words && <span className="eq-pill gray" style={{ fontSize: 10 }}>≤{t.max_words}w</span>}
                      <span style={{ fontSize: 10.5, color: 'var(--eq-ink-3)' }}>peso {t.weight}×</span>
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
        ariaLabel="Personalizar Arena"
        style={{ maxWidth: 520 }}
      >
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">Personalizar Arena em 10 segundos</h3>
              <button className="st-icon-btn" aria-label="Close" onClick={() => setProfileOpen(false)}>
                <X size={14} />
              </button>
            </div>
            <form
              onSubmit={handleGenerateProfileSuite}
              style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 12 }}
            >
              <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', lineHeight: 1.45 }}>
                Funciona mesmo no Dia 0 (zero histórico). Combina seu perfil, o <strong>DNA real do seu repositório</strong> (arquivos + commits) e pedidos recentes sanitizados.
              </div>

              <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 10 }}>
                <div>
                  <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                    Seu papel principal
                  </label>
                  <select className="eq-input" value={pRole} onChange={(e) => setPRole(e.target.value)}>
                    {ROLE_OPTIONS.map((r) => (
                      <option key={r.id} value={r.id}>{r.label}</option>
                    ))}
                  </select>
                </div>
                <div>
                  <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                    Idioma das respostas
                  </label>
                  <select className="eq-input" value={pLang} onChange={(e) => setPLang(e.target.value)}>
                    <option value="pt">Português (Brasil)</option>
                    <option value="en">English</option>
                  </select>
                </div>
              </div>

              <div>
                <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                  Stack principal (11+ linguagens)
                </label>
                <select className="eq-input" value={pStack} onChange={(e) => setPStack(e.target.value)}>
                  {STACK_OPTIONS.map((s) => (
                    <option key={s.id} value={s.id}>{s.label}</option>
                  ))}
                </select>
              </div>

              <div>
                <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                  Pasta do projeto para ler DNA real (opcional)
                </label>
                {detectedRepos.length > 0 && (
                  <div style={{ display: 'flex', gap: 5, flexWrap: 'wrap', marginBottom: 6 }}>
                    {detectedRepos.slice(0, 5).map((r) => (
                      <button
                        key={r.path}
                        type="button"
                        className={`eq-btn sm ${pRepoPath === r.path ? 'primary' : 'soft'}`}
                        style={{ fontSize: 11, padding: '2px 8px' }}
                        onClick={() => setPRepoPath(r.path)}
                      >
                        {r.name}
                      </button>
                    ))}
                  </div>
                )}
                <input
                  className="eq-input mono"
                  placeholder="Ex: D:/Dev/meu-projeto"
                  value={pRepoPath}
                  onChange={(e) => setPRepoPath(e.target.value)}
                />
              </div>

              <label style={{ display: 'flex', alignItems: 'center', gap: 8, fontSize: 12.5, cursor: 'pointer' }}>
                <input
                  type="checkbox"
                  checked={pIncludeReplay}
                  onChange={(e) => setPIncludeReplay(e.target.checked)}
                />
                Incluir Replay sanitizado dos meus pedidos recentes no Claude / Antigravity (chaves e e-mails removidos)
              </label>

              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
                <button type="button" className="eq-btn soft" onClick={() => setProfileOpen(false)}>
                  Cancelar
                </button>
                <button type="submit" className="eq-btn primary" disabled={busy === 'profile'}>
                  <Sparkles size={12} /> {busy === 'profile' ? tr('Gerando suite…', 'Generating suite…') : tr('Gerar minha suite', 'Generate my suite')}
                </button>
              </div>
            </form>
      </Overlay>

      {/* MODAL 2: Co-Design with Claude / Codex / Gemini / Local + 1-Click MCP Prompt */}
      <Overlay
        open={coDesignOpen}
        onClose={() => setCoDesignOpen(false)}
        variant="modal"
        ariaLabel="Co-criar Benchmark"
        style={{ maxWidth: 540 }}
      >
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">Co-criar Benchmark com sua IA Frontier</h3>
              <button className="st-icon-btn" aria-label="Close" onClick={() => setCoDesignOpen(false)}>
                <X size={14} />
              </button>
            </div>
            <form
              onSubmit={handleCoDesignSubmit}
              style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 12 }}
            >
              <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', lineHeight: 1.45 }}>
                O Equinox envia um dossiê enxuto e sanitizado (DNA do repo + histórico real + falhas antigas da GPU local) para a IA que você escolher desenhar <strong>5 desafios sob medida</strong>.
              </div>

              <div>
                <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 6 }}>
                  Escolha o arquiteto
                </label>
                <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                  {architects.map((arch) => (
                    <button
                      key={arch}
                      type="button"
                      className={`eq-btn sm ${coArchitect === arch ? 'primary' : 'soft'}`}
                      onClick={() => setCoArchitect(arch)}
                    >
                      {coArchitect === arch && <Check size={11} />}
                      {ARCHITECT_LABELS[arch] ?? arch}
                    </button>
                  ))}
                </div>
              </div>

              <div style={{ display: 'grid', gridTemplateColumns: '1fr 125px', gap: 8 }}>
                <div>
                  <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                    Projeto alvo (opcional)
                  </label>
                  <input
                    className="eq-input mono"
                    placeholder="Ex: D:/Dev/meu-projeto"
                    value={coRepoPath}
                    onChange={(e) => setCoRepoPath(e.target.value)}
                  />
                </div>
                <div>
                  <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                    Idioma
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
                      onClick={() => setCoRepoPath(r.path)}
                    >
                      {r.name}
                    </button>
                  ))}
                </div>
              )}

              <div>
                <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                  Foco extra (opcional)
                </label>
                <input
                  className="eq-input"
                  placeholder="Ex: priorizar testes Vitest, refatoração de hooks React e migrações SQL"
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
                  <strong>Dica Ouro (MCP ao vivo):</strong> já está numa sessão quente no Claude, Codex ou Antigravity? Copie o comando para ele usar a memória viva da conversa e chamar <code className="mono">equinox_arena_curate</code>.
                </div>
                <button
                  type="button"
                  className="eq-btn soft sm"
                  style={{ flexShrink: 0 }}
                  onClick={handleCopyMcpPrompt}
                >
                  {mcpCopied ? <Check size={12} /> : <Copy size={12} />}
                  {mcpCopied ? 'Copiado!' : 'Copiar prompt MCP'}
                </button>
              </div>

              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 2 }}>
                <button type="button" className="eq-btn soft" onClick={() => setCoDesignOpen(false)}>
                  Cancelar
                </button>
                <button
                  type="submit"
                  className="eq-btn primary"
                  disabled={busy !== null}
                >
                  <Wand2 size={12} />
                  {busy?.startsWith('codesign_')
                    ? `Co-criando com ${ARCHITECT_LABELS[coArchitect] ?? coArchitect}…`
                    : `Co-criar com ${ARCHITECT_LABELS[coArchitect] ?? coArchitect}`}
                </button>
              </div>
            </form>
      </Overlay>

      {/* MODAL 3: Clean New Custom Task Modal */}
      <Overlay
        open={newTaskOpen}
        onClose={() => setNewTaskOpen(false)}
        variant="modal"
        ariaLabel="Nova tarefa de benchmark"
        style={{ maxWidth: 520 }}
      >
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">Nova tarefa de benchmark customizada</h3>
              <button className="st-icon-btn" aria-label="Close" onClick={() => setNewTaskOpen(false)}>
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
                    Nome da tarefa
                  </label>
                  <input
                    className="eq-input"
                    placeholder="Ex: Migração SQL Supabase segura"
                    value={tTitle}
                    onChange={(e) => setTTitle(e.target.value)}
                    required
                  />
                </div>
                <div>
                  <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                    Categoria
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
                  Prompt real que você quer testar nas IAs locais
                </label>
                <textarea
                  className="eq-input"
                  rows={4}
                  placeholder="Cole uma tarefa real do seu projeto…"
                  value={tPrompt}
                  onChange={(e) => setTPrompt(e.target.value)}
                  required
                />
              </div>

              <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 8 }}>
                <div>
                  <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                    Deve conter (vírgula)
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
                    Evitar (vírgula)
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
                  Exigir JSON 100% válido
                </label>
                <div>
                  <label style={{ display: 'block', fontSize: 11.5, fontWeight: 600, marginBottom: 4 }}>
                    Máx. palavras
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
                    Peso (1–3)
                  </label>
                  <select
                    className="eq-input"
                    value={tWeight}
                    onChange={(e) => setTWeight(Number(e.target.value))}
                  >
                    <option value={1}>1× Normal</option>
                    <option value={2}>2× Alta</option>
                    <option value={3}>3× Crítica</option>
                  </select>
                </div>
              </div>

              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
                <button type="button" className="eq-btn soft" onClick={() => setNewTaskOpen(false)}>
                  Cancelar
                </button>
                <button type="submit" className="eq-btn primary" disabled={busy === 'create_task'}>
                  Salvar tarefa
                </button>
              </div>
            </form>
      </Overlay>
    </div>
  );
}
