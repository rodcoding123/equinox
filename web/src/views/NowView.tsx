import { useEffect, useRef, useState } from 'react';
import { Overlay } from '../components/Overlay';
import {
  ArrowRight,
  BookOpen,
  Check,
  Code2,
  Copy,
  FolderGit2,
  MessageSquare,
  RefreshCw,
  Search,
  Send,
  ShieldAlert,
  ShieldCheck,
  Sparkles,
  X,
} from 'lucide-react';
import {
  AgoraBlocker,
  AgoraSnapshot,
  api,
  ChatMessage,
  CodeMapSummary,
  CodeSymbol,
  CouncilReviewResult,
  EconomicsReport,
  fmtMoney,
  fmtTime,
  fmtTokens,
  GuardHookStatus,
  GuardReport,
  OverviewPayload,
  ProjectPulse,
  ProviderLanePulse,
  ReviewCard,
  SetupStatus,
  WikiPage,
} from '../api';
import { fetchCached, getCached, invalidateCachedPrefix, setCached } from '../cache';
import { useLocale } from '../i18n';

interface Props {
  overview: OverviewPayload;
  setup: SetupStatus;
  refreshTick: number;
  onNavigate: (tab: 'now' | 'flow' | 'health') => void;
  onOpenSettings: (section?: 'connections' | 'local' | 'memory' | 'rules' | 'remote') => void;
  onOpenHealthDrawer: (drawer: 'gateway' | 'filter' | 'waterfall' | 'kaizen' | 'report' | 'economics') => void;
  onRefresh: () => void;
  onToast: (msg: string) => void;
}

const PROVIDER_DOT: Record<string, string> = {
  Claude: '#c25e2c',
  Codex: 'var(--eq-ink-1)',
  Antigravity: '#0066ff',
  'GPU Local': '#15803d',
};

export function NowView({
  overview,
  setup,
  refreshTick,
  onNavigate,
  onOpenSettings,
  onOpenHealthDrawer,
  onRefresh,
  onToast,
}: Props) {
  const { t } = useLocale();
  const [agora, setAgora] = useState<AgoraSnapshot | null>(() => getCached('agora'));
  const [econ, setEcon] = useState<EconomicsReport | null>(() => getCached('economics:30'));
  const [econStatus, setEconStatus] = useState<'loading' | 'ready' | 'error'>(() =>
    getCached('economics:30') ? 'ready' : 'loading'
  );
  const [summarizing, setSummarizing] = useState(false);
  const [quickstartDismissed, setQuickstartDismissed] = useState<boolean>(() => {
    try {
      return localStorage.getItem('equinox_quickstart_dismissed') === '1';
    } catch {
      return false;
    }
  });
  const autoSummarizedRef = useRef(false);

  // Project Executive Slide-Over Drawer (keyed by canonical project_key so same-name repos NEVER collide!)
  const [selectedProjKey, setSelectedProjKey] = useState<string | null>(null);
  const activeProjKeyRef = useRef<string | null>(null);
  useEffect(() => {
    activeProjKeyRef.current = selectedProjKey;
  }, [selectedProjKey]);
  const [drawerTab, setDrawerTab] = useState<'summary' | 'review' | 'wiki' | 'codemap'>('summary');
  const [wikiPages, setWikiPages] = useState<WikiPage[]>([]);
  const [activeWikiPage, setActiveWikiPage] = useState<string>('index.md');
  const [codeMap, setCodeMap] = useState<CodeMapSummary | null>(null);
  const [symQuery, setSymQuery] = useState('');
  const [symHits, setSymHits] = useState<CodeSymbol[]>([]);
  const [busyDrawer, setBusyDrawer] = useState<string | null>(null);
  const [liveReview, setLiveReview] = useState<ReviewCard | null>(null);
  const [councilResult, setCouncilResult] = useState<CouncilReviewResult | null>(null);
  const [councilBusyProject, setCouncilBusyProject] = useState<string | null>(null);
  const [guardStatus, setGuardStatus] = useState<GuardHookStatus | null>(null);
  const [guardStatusState, setGuardStatusState] = useState<'idle' | 'checking' | 'ready' | 'error'>('idle');
  const [guardReport, setGuardReport] = useState<GuardReport | null>(null);
  const [guardBusy, setGuardBusy] = useState(false);
  const wikiReqGenRef = useRef(0);
  const guardStatusGenRef = useRef(0);
  const guardScanGenRef = useRef(0);
  const [projFilter, setProjFilter] = useState('');
  const [statusFilter, setStatusFilter] = useState<'all' | 'active' | 'attention'>('all');
  const [showIdleProjects, setShowIdleProjects] = useState(false);

  // Floating Modals (zero forms exposed on the main page!)
  const [askOpen, setAskOpen] = useState(false);
  const [askMode, setAskMode] = useState<'auto' | 'local' | 'claude' | 'codex' | 'gemini'>('auto');
  const [askPrompt, setAskPrompt] = useState('');
  const [chatMsgs, setChatMsgs] = useState<ChatMessage[]>([]);
  const [asking, setAsking] = useState(false);

  const [handoffOpen, setHandoffOpen] = useState(false);
  const [hfProj, setHfProj] = useState('');
  const [hfRepo, setHfRepo] = useState('');
  const [hfFrom, setHfFrom] = useState('claude');
  const [hfTo, setHfTo] = useState('codex');
  const [hfSessionId, setHfSessionId] = useState<string | undefined>(undefined);
  const [hfDone, setHfDone] = useState('');
  const [hfNext, setHfNext] = useState('');
  const [savingHf, setSavingHf] = useState(false);

  // Per-view request generation guards so superseded or invalidated fetches NEVER paint stale UI state!
  const agoraGenRef = useRef(0);
  const econGenRef = useRef(0);
  const lastRefreshTickRef = useRef(refreshTick);

  useEffect(() => {
    const isActualRefresh = refreshTick !== lastRefreshTickRef.current;
    lastRefreshTickRef.current = refreshTick;
    const aGen = ++agoraGenRef.current;
    const eGen = ++econGenRef.current;
    fetchCached('agora', () => api.agoraGet(), { maxAgeMs: 25_000, force: isActualRefresh })
      .then((snap) => {
        if (agoraGenRef.current !== aGen) return;
        setAgora(snap);
        if (snap.needs_gpu_summary && !autoSummarizedRef.current) {
          autoSummarizedRef.current = true;
          setSummarizing(true);
          api
            .agoraSummarize()
            .then((s) => {
              if (agoraGenRef.current !== aGen) return;
              setCached('agora', s);
              setAgora(s);
            })
            .catch(() => {})
            .finally(() => setSummarizing(false));
        }
      })
      .catch(() => {});
    fetchCached('economics:30', () => api.economics(30), { maxAgeMs: 45_000, force: isActualRefresh })
      .then((rep) => {
        if (econGenRef.current !== eGen) return;
        setEcon(rep);
        setEconStatus('ready');
      })
      .catch(() => {
        if (econGenRef.current !== eGen) return;
        setEconStatus((prev) => (prev === 'ready' ? 'ready' : 'error'));
      });
  }, [refreshTick]);

  const projKey = (p: ProjectPulse) => p.project_key || p.repo_path || p.project;

  const selectedProject: ProjectPulse | null =
    agora?.projects.find((p) => projKey(p) === selectedProjKey) ?? null;

  function fetchGuardStatusForRepo(reqKey: string, repoPath: string) {
    const sGen = ++guardStatusGenRef.current;
    setGuardStatusState('checking');
    api
      .guardStatus(repoPath)
      .then((st) => {
        if (guardStatusGenRef.current !== sGen || activeProjKeyRef.current !== reqKey) return;
        setGuardStatus(st);
        setGuardStatusState('ready');
      })
      .catch(() => {
        if (guardStatusGenRef.current !== sGen || activeProjKeyRef.current !== reqKey) return;
        setGuardStatus(null);
        setGuardStatusState('error');
      });
  }

  function openProjectDrawer(proj: ProjectPulse, initialTab: 'summary' | 'review' | 'wiki' | 'codemap' = 'summary') {
    const reqKey = projKey(proj);
    const wGen = ++wikiReqGenRef.current;
    guardScanGenRef.current += 1;
    activeProjKeyRef.current = reqKey;
    setSelectedProjKey(reqKey);
    setDrawerTab(initialTab);
    setLiveReview(proj.latest_review);
    setCouncilResult(null);
    setCodeMap(null);
    setSymHits([]);
    setSymQuery('');
    // M10-04: Reset Wiki pages immediately on project switch so Project A's Wiki never bleeds into Project B!
    setWikiPages([]);
    setActiveWikiPage('index.md');
    setGuardStatus(null);
    setGuardReport(null);
    setGuardBusy(false);
    if (proj.repo_path) {
      api
        .wikiList(proj.repo_path)
        .then((r) => {
          if (wikiReqGenRef.current !== wGen || activeProjKeyRef.current !== reqKey) return;
          setWikiPages(r.pages);
          setActiveWikiPage(r.pages[0]?.name ?? 'index.md');
        })
        .catch(() => {
          if (wikiReqGenRef.current !== wGen || activeProjKeyRef.current !== reqKey) return;
          setWikiPages([]);
        });
      fetchGuardStatusForRepo(reqKey, proj.repo_path);
    } else {
      guardStatusGenRef.current += 1;
      setGuardStatusState('idle');
    }
  }

  async function handleToggleGuardHook() {
    // M10-03: Require confirmed Guard status before allowing install/remove mutation, and own busy-state cleanup directly!
    if (!selectedProject?.repo_path || guardBusy || guardStatusState !== 'ready' || !guardStatus) return;
    const reqKey = projKey(selectedProject);
    const sGen = ++guardStatusGenRef.current;
    setGuardBusy(true);
    try {
      const installing = !(guardStatus.installed && guardStatus.reachable);
      const res = installing
        ? await api.guardInstall(selectedProject.repo_path)
        : await api.guardUninstall(selectedProject.repo_path);
      if (guardStatusGenRef.current !== sGen || activeProjKeyRef.current !== reqKey) return;
      setGuardStatus(res.status);
      setGuardStatusState('ready');
      if (installing) {
        if (res.status.installed && res.status.reachable) {
          onToast(t('Pre-commit Guard ativado neste repositório.', 'Pre-commit Guard enabled for this repository.'));
        } else {
          onToast(
            t(
              'Bloco gravado, mas o hook pré-commit não está alcançável — verifique o caminho do binário ou comandos anteriores.',
              'Block written, but the pre-commit hook is unreachable — check earlier hook commands or binary path.'
            )
          );
        }
      } else {
        onToast(t('Pre-commit Guard removido (demais hooks preservados).', 'Pre-commit Guard removed (other hooks preserved).'));
      }
    } catch (err) {
      if (guardStatusGenRef.current !== sGen || activeProjKeyRef.current !== reqKey) return;
      setGuardStatusState('error');
      onToast(err instanceof Error ? err.message : t('Falha ao atualizar Pre-commit Guard.', 'Failed to update Pre-commit Guard.'));
    } finally {
      if (activeProjKeyRef.current === reqKey) {
        setGuardBusy(false);
      }
    }
  }

  async function handleQuickGuardScan() {
    if (!selectedProject?.repo_path || guardBusy) return;
    const reqKey = projKey(selectedProject);
    const scanGen = ++guardScanGenRef.current;
    setGuardBusy(true);
    try {
      const rep = await api.guardScan(selectedProject.repo_path, false);
      if (guardScanGenRef.current !== scanGen || activeProjKeyRef.current !== reqKey) return;
      setGuardReport(rep);
      const cov = rep.coverage_complete
        ? t('cobertura completa', 'complete coverage')
        : t('cobertura parcial', 'partial coverage');
      if (rep.passed) {
        onToast(
          t(
            `Guard PASS (${cov}): ${rep.files_scanned} arquivo(s) sem bloqueadores.`,
            `Guard PASS (${cov}): ${rep.files_scanned} file(s) scanned, 0 blockers.`
          )
        );
      } else {
        onToast(
          t(
            `Guard BLOQUEOU (${rep.risks.length} risco(s)): ${rep.risks[0] || ''}`,
            `Guard BLOCKED (${rep.risks.length} issue(s)): ${rep.risks[0] || ''}`
          )
        );
      }
    } catch (err) {
      if (guardScanGenRef.current !== scanGen || activeProjKeyRef.current !== reqKey) return;
      onToast(err instanceof Error ? err.message : t('Falha ao rodar scan do Guard.', 'Failed to run Guard scan.'));
    } finally {
      if (guardScanGenRef.current === scanGen) {
        setGuardBusy(false);
      }
    }
  }

  async function handleManualSummarize() {
    const gen = ++agoraGenRef.current;
    setSummarizing(true);
    try {
      const next = await api.agoraSummarize();
      if (agoraGenRef.current !== gen) return;
      setCached('agora', next);
      setAgora(next);
      onToast(t('Resumos atualizados na GPU local.', 'Summaries updated on local GPU.'));
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Não foi possível resumir agora.', 'Could not refresh summaries right now.'));
    } finally {
      setSummarizing(false);
    }
  }

  async function handleProtectCollision(b: AgoraBlocker) {
    if (!b.repo_path) {
      onNavigate('flow');
      return;
    }
    const match =
      agora?.projects.find((p) => b.project_key && projKey(p) === b.project_key) ??
      agora?.projects.find((p) => b.repo_path && p.repo_path === b.repo_path);
    const holder = match?.sessions[0]?.provider?.toLowerCase() || 'claude';
    try {
      const res = await api.orchestratorLeaseAcquire({
        repo_path: b.repo_path,
        files: ['*'],
        holder_provider: holder,
        reason: `Equinox 1-click collision guard (${b.project})`,
        ttl_mins: 20,
      });
      invalidateCachedPrefix('agora');
      invalidateCachedPrefix('topology');
      // H3: Report truthful lease outcome — NEVER emit success if conflicts occurred or 0 leases were acquired!
      if (res.conflicts && res.conflicts.length > 0) {
        const c = res.conflicts[0];
        onToast(
          t(
            `Conflito de trava em ${b.project}: já reservado por ${c.held_by_provider} (${c.existing_pattern}).`,
            `Lease conflict in ${b.project}: already held by ${c.held_by_provider} (${c.existing_pattern}).`
          )
        );
        onNavigate('flow');
        return;
      }
      if (!res.acquired || res.acquired.length === 0) {
        onToast(
          t(
            `Nenhuma trava adquirida para ${b.project} — verifique no Fluxo.`,
            `No file lease acquired for ${b.project} — inspect under Flow.`
          )
        );
        onNavigate('flow');
        return;
      }
      onToast(
        t(
          `Arquivos de ${b.project} protegidos para ${holder} (${res.acquired[0].file_pattern}, 20 min).`,
          `Files in ${b.project} leased for ${holder} (${res.acquired[0].file_pattern}, 20 min).`
        )
      );
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Não foi possível proteger arquivos.', 'Could not acquire file lease.'));
      onNavigate('flow');
    }
  }

  async function handleClaimHandoff(id: string) {
    try {
      const res = await api.handoffClaim(id, 'dashboard');
      if (!navigator.clipboard?.writeText) {
        onToast('Bastão obtido, mas o navegador bloqueou a cópia automática.');
        onRefresh();
        return;
      }
      try {
        await navigator.clipboard.writeText(res.markdown);
        onToast('Prompt de retomada copiado para a área de transferência.');
      } catch {
        onToast('Bastão obtido, mas não foi possível copiar para a área de transferência.');
      }
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao copiar retomada.');
    }
  }

  async function handleGenerateReview(engine: 'local' | 'codex' | 'claude') {
    if (!selectedProject?.repo_path) return;
    const reqKey = projKey(selectedProject);
    setBusyDrawer(`rev_${engine}`);
    try {
      const card = await api.reviewGenerate({
        repo_path: selectedProject.repo_path,
        project: selectedProject.project,
        reviewer_engine: engine,
      });
      if (activeProjKeyRef.current === reqKey) {
        setLiveReview(card);
        setCouncilResult(null);
      }
      onToast(`Revisão concluída via ${engine === 'local' ? 'GPU local' : engine}.`);
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao revisar diff.');
    } finally {
      setBusyDrawer(null);
    }
  }

  async function handleRunCouncil(proj: ProjectPulse, openDrawerAfter = true) {
    if (!proj.repo_path) {
      onToast(t('Este projeto não tem caminho Git local detectado.', 'This project has no local Git repository path detected.'));
      return;
    }
    const primaryAuthor = proj.sessions[0]?.provider?.toLowerCase();
    const key = projKey(proj);
    setCouncilBusyProject(key);
    setBusyDrawer('rev_council');
    try {
      const res = await api.reviewCouncil({
        repo_path: proj.repo_path,
        project: proj.project,
        author_provider: primaryAuthor && ['claude', 'codex', 'gemini'].includes(primaryAuthor) ? primaryAuthor : undefined,
        notify_author: true,
      });
      if (openDrawerAfter) {
        // Route project switches through `openProjectDrawer` so Guard status/report & Wiki ALWAYS reset & fetch cleanly!
        if (activeProjKeyRef.current !== key) {
          openProjectDrawer(proj, 'review');
        } else {
          setDrawerTab('review');
        }
        setLiveReview(res.card);
        setCouncilResult(res);
      } else if (activeProjKeyRef.current === key) {
        setLiveReview(res.card);
        setCouncilResult(res);
      }
      onToast(
        res.deduplicated
          ? `Revisão recente idêntica reutilizada (0 tokens extras · ${res.coverage_pct ?? 100}% cob.).`
          : res.consensus === 'unanimous_pass'
            ? `Conselho aprovou ${proj.project} por unanimidade (100% do diff).`
            : `Conselho sinalizou pontos em ${proj.project}${res.notified_author ? ' e avisou o autor na Inbox.' : '.'}`
      );
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao rodar Conselho Adversarial.');
    } finally {
      setCouncilBusyProject(null);
      setBusyDrawer(null);
    }
  }

  async function handleApproveReview(id: string) {
    try {
      const res = await api.reviewApprove(id);
      if (!res.ok) {
        onToast(t('Não foi possível confirmar a aprovação no servidor.', 'Could not confirm approval on server.'));
        return;
      }
      setLiveReview((cur) => (cur && cur.id === id ? { ...cur, approved: true } : cur));
      onToast(t('Revisão marcada como aprovada.', 'Review marked as approved.'));
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao aprovar.', 'Approval failed.'));
    }
  }

  async function handleRequestFix(cardId: string) {
    if (!selectedProject) return;
    const rawAuthor = selectedProject.sessions[0]?.provider?.toLowerCase() || 'claude';
    const target = ['claude', 'codex', 'gemini', 'local'].includes(rawAuthor) ? rawAuthor : 'claude';
    setBusyDrawer('req_fix');
    try {
      await api.reviewRequestFix(cardId, { to_provider: target });
      onToast(t(`Pedido de correção enviado para a Inbox de ${target}.`, `Fix request delivered to ${target}'s Inbox.`));
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao enviar pedido de correção.', 'Failed to send fix request.'));
    } finally {
      setBusyDrawer(null);
    }
  }

  async function handleCompileWiki() {
    if (!selectedProject?.repo_path) return;
    const reqKey = projKey(selectedProject);
    const repoPath = selectedProject.repo_path;
    const wGen = ++wikiReqGenRef.current;
    setBusyDrawer('wiki');
    try {
      const r = await api.wikiCompile(repoPath, true);
      if (wikiReqGenRef.current !== wGen || activeProjKeyRef.current !== reqKey) return;
      onToast(r.message);
      const list = await api.wikiList(repoPath);
      if (wikiReqGenRef.current !== wGen || activeProjKeyRef.current !== reqKey) return;
      setWikiPages(list.pages);
      setActiveWikiPage(list.pages[0]?.name ?? 'index.md');
      onRefresh();
    } catch (err) {
      if (wikiReqGenRef.current !== wGen || activeProjKeyRef.current !== reqKey) return;
      onToast(err instanceof Error ? err.message : t('Erro ao compilar Wiki.', 'Failed to compile Wiki.'));
    } finally {
      if (activeProjKeyRef.current === reqKey) {
        setBusyDrawer(null);
      }
    }
  }

  async function handleBuildCodeMap() {
    if (!selectedProject?.repo_path) return;
    const reqKey = projKey(selectedProject);
    setBusyDrawer('map');
    try {
      const sum = await api.codemapBuild(selectedProject.repo_path);
      if (activeProjKeyRef.current !== reqKey) return;
      setCodeMap(sum);
      onToast(
        t(
          `Mapa indexado: ${sum.symbols_indexed} símbolos em ${sum.duration_ms}ms.`,
          `Code map indexed: ${sum.symbols_indexed} symbols in ${sum.duration_ms}ms.`
        )
      );
    } catch (err) {
      if (activeProjKeyRef.current !== reqKey) return;
      onToast(err instanceof Error ? err.message : t('Erro ao mapear código.', 'Failed to build code map.'));
    } finally {
      setBusyDrawer(null);
    }
  }

  async function handleSearchSymbol(e: React.FormEvent) {
    e.preventDefault();
    if (!selectedProject?.repo_path || !symQuery.trim()) return;
    setBusyDrawer('sym');
    try {
      const r = await api.codemapSearch(selectedProject.repo_path, symQuery.trim());
      setSymHits(r.symbols);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao buscar símbolo.');
    } finally {
      setBusyDrawer(null);
    }
  }

  async function openAskModal() {
    setAskOpen(true);
    try {
      const r = await api.chatList();
      setChatMsgs(r.messages);
    } catch {
      // ignore
    }
  }

  async function handleAsk(e: React.FormEvent) {
    e.preventDefault();
    if (!askPrompt.trim()) return;
    setAsking(true);
    try {
      const res = await api.chatSend({ mode: askMode, prompt: askPrompt.trim() });
      setChatMsgs((prev) => [...prev, res.user_message, res.assistant_message]);
      setAskPrompt('');
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao enviar pedido.');
    } finally {
      setAsking(false);
    }
  }

  async function handleSaveHandoff(e: React.FormEvent) {
    e.preventDefault();
    if (!hfProj.trim() || !hfRepo.trim()) return;
    setSavingHf(true);
    try {
      await api.handoffCapture({
        live_session_id: hfSessionId,
        project: hfProj.trim(),
        repo_path: hfRepo.trim(),
        source_provider: hfFrom,
        target_provider: hfTo,
        title: hfDone.trim() || `Bastão ${hfProj.trim()}`,
        pending_next_steps: hfNext.trim() || 'Continuar próxima etapa',
      });
      setHandoffOpen(false);
      setHfSessionId(undefined);
      setHfDone('');
      setHfNext('');
      onToast('Passagem de bastão salva para as outras IAs.');
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao salvar bastão.');
    } finally {
      setSavingHf(false);
    }
  }

  const localReady = setup.local_ready || overview.engine.status === 'ready';
  const connectedCount = [setup.claude_connected, setup.codex_connected, setup.gemini_connected].filter(Boolean).length;
  const showQuickstart = !quickstartDismissed && (connectedCount === 0 || !localReady);
  const shortMobileLabel = (provider: string) =>
    provider === 'gemini' ? 'AGY' : provider === 'local' ? 'GPU' : provider === 'claude' ? 'Claude' : 'Codex';

  function closeHandoffModal() {
    setHandoffOpen(false);
    setHfSessionId(undefined);
  }

  function openManualHandoff() {
    setHfSessionId(undefined);
    setHfDone('');
    setHfNext('');
    setHandoffOpen(true);
  }
  function openCleanHandoffForProject(p: ProjectPulse) {
    // Reset stale draft fields whenever switching projects so instructions NEVER leak across repos!
    setHfDone('');
    setHfNext('');
    setHfProj(p.project);
    setHfRepo(p.repo_path || '');
    // Pick the heaviest session (not arbitrarily sessions[0]) as the source provider & session ID!
    const heaviest = p.sessions.reduce(
      (best, cur) => (!best || cur.billable_tokens > best.billable_tokens ? cur : best),
      p.sessions[0]
    );
    setHfSessionId(heaviest?.id);
    const prov = heaviest?.provider?.toLowerCase();
    if (prov && ['claude', 'codex', 'gemini'].includes(prov)) {
      setHfFrom(prov);
      // Use canonical backend provider ID (`coolest_provider_id`) so "Antigravity / Gemini" resolves accurately to "gemini"!
      const rawCoolest = (agora?.coolest_provider_id || agora?.coolest_provider || '').toLowerCase();
      const coolest = rawCoolest.includes('gemini') || rawCoolest.includes('antigravity')
        ? 'gemini'
        : rawCoolest.includes('codex')
          ? 'codex'
          : rawCoolest.includes('claude')
            ? 'claude'
            : '';
      setHfTo(
        coolest && coolest !== prov && ['claude', 'codex', 'gemini'].includes(coolest)
          ? coolest
          : prov === 'claude'
            ? 'codex'
            : 'claude'
      );
    }
    setHandoffOpen(true);
  }

  function translateLaneStatus(raw: string): string {
    if (t('pt', 'en') === 'pt') return raw;
    if (raw.startsWith('Trabalhando')) return raw.replace('Trabalhando', 'Working');
    if (raw.startsWith('Aguardando')) return raw.replace('Aguardando', 'Waiting');
    if (raw.startsWith('Conflito')) return raw.replace('Conflito', 'Conflict');
    if (raw.startsWith('Pronto')) return raw.replace('Pronto', 'Ready');
    if (raw.startsWith('Rodando')) return raw.replace('Rodando', 'Running');
    if (raw === 'Revisou') return 'Reviewed';
    if (raw.includes('entregue(s)')) return raw.replace('entregue(s)', 'done');
    if (raw.includes('entrega(s)')) return raw.replace('entrega(s)', 'done');
    return raw;
  }

  function translateHeroHeadline(): string {
    if (!agora) return t('Carregando panorama…', 'Loading workspace overview…');
    if (t('pt', 'en') === 'pt') return agora.pulse_headline_pt;
    if (agora.blockers.length > 0) {
      return agora.blockers.length === 1
        ? '1 item needs your attention'
        : `${agora.blockers.length} items need your attention`;
    }
    const working = agora.projects.filter((p) => p.state === 'working').length;
    if (working > 0) {
      return working === 1 ? '1 project in progress · all flowing' : `${working} projects in progress · all flowing`;
    }
    return agora.projects.length > 0
      ? `${agora.projects.length} projects synced · all calm`
      : 'All calm · ready to start';
  }
  const findQ = (p: string) => agora?.quotas.find((q) => q.provider === p);
  const claudeQ = findQ('claude');
  const codexQ = findQ('codex');
  const geminiQ = findQ('gemini');

  const currency = econ?.currency ?? 'USD';
  const usdToBrl = econ?.usd_to_brl ?? 5.5;
  const savedMonthlyUsd = econ?.savings?.direct_equinox_saved_usd ?? 0;
  const potentialMoreUsd =
    econ?.potential_monthly_savings_usd ??
    (econ?.opportunities ?? []).reduce((acc, o) => acc + (o.est_monthly_usd || 0), 0);
  const topOpportunity = econ?.opportunities?.[0] ?? null;

  const allProjects = agora?.projects ?? [];
  const attentionCount = allProjects.filter((p) => p.state === 'attention').length;
  const activeCount = allProjects.filter((p) => p.state !== 'calm').length;
  const queryNorm = projFilter.trim().toLowerCase();
  const filteredByStatus =
    statusFilter === 'attention'
      ? allProjects.filter((p) => p.state === 'attention')
      : statusFilter === 'active'
        ? allProjects.filter((p) => p.state !== 'calm')
        : allProjects;
  const filteredProjects = queryNorm
    ? filteredByStatus.filter(
        (p) =>
          p.project.toLowerCase().includes(queryNorm) ||
          p.headline_pt.toLowerCase().includes(queryNorm) ||
          p.providers.some((pr) => pr.toLowerCase().includes(queryNorm))
      )
    : filteredByStatus;
  const activeProjects = filteredProjects.filter((p) => p.state !== 'calm');
  const idleProjects = filteredProjects.filter((p) => p.state === 'calm');
  const visibleProjects =
    queryNorm || showIdleProjects || statusFilter !== 'all' || activeProjects.length === 0
      ? filteredProjects
      : activeProjects;

  function fallbackLanes(p: ProjectPulse): ProviderLanePulse[] {
    if (p.provider_lanes && p.provider_lanes.length === 4) return p.provider_lanes;
    return [
      { provider: 'claude', label: 'Claude', state: p.providers.includes('Claude') ? 'working' : 'none', session_count: 0, status_pt: p.providers.includes('Claude') ? 'Ativo' : '—', detail_pt: '' },
      { provider: 'codex', label: 'Codex', state: p.providers.includes('Codex') ? 'working' : 'none', session_count: 0, status_pt: p.providers.includes('Codex') ? 'Ativo' : '—', detail_pt: '' },
      { provider: 'gemini', label: 'Antigravity', state: p.providers.includes('Antigravity') ? 'working' : 'none', session_count: 0, status_pt: p.providers.includes('Antigravity') ? 'Ativo' : '—', detail_pt: '' },
      { provider: 'local', label: 'GPU Local', state: p.recent_deliveries.length > 0 ? 'idle' : 'none', session_count: p.recent_deliveries.length, status_pt: p.recent_deliveries.length > 0 ? `${p.recent_deliveries.length} entrega(s)` : '—', detail_pt: '' },
    ];
  }

  return (
    <div>
      {/* 1. CABEÇALHO CALMO — Em 2 segundos: tudo bem ou o que precisa de você */}
      <div className="st-page-head">
        <div>
          <h1 className="st-h1">{translateHeroHeadline()}</h1>
          <p className="st-sub">
            {t(
              agora?.recommended_ai_pt || 'Sincronizando seus projetos e IAs locais…',
              agora
                ? `Coolest quota right now: ${agora.coolest_provider} · ${agora.projects.length} synced project(s)`
                : 'Syncing your projects and local GPU…'
            )}
          </p>
        </div>
        <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
          <button
            className="st-icon-btn"
            onClick={handleManualSummarize}
            disabled={summarizing}
            title={t('Atualizar resumos na GPU local ($0)', 'Refresh summaries on local GPU')}
            aria-label={t('Atualizar resumos', 'Refresh summaries')}
          >
            <RefreshCw size={13} className={summarizing ? 'spin' : ''} />
          </button>
          <button className="eq-btn soft sm" onClick={openManualHandoff}>
            {t('+ Bastão', '+ Handoff')}
          </button>
          <button className="eq-btn primary sm" onClick={openAskModal}>
            <MessageSquare size={12} /> {t('Perguntar às IAs', 'Ask AIs')}
          </button>
        </div>
      </div>

      {/* 1.5 GUIDED 60-SECOND FIRST-RUN QUICKSTART (appears only when 0 AIs connected or GPU inactive) */}
      {showQuickstart && (
        <section className="eq-quickstart" aria-label={t('Configuração rápida em 60 segundos', '60-second quickstart')}>
          <div className="eq-quickstart-head">
            <div>
              <strong>{t('Configure o Equinox em 60 segundos', 'Set up Equinox in 60 seconds')}</strong>
              <span style={{ fontSize: 12, color: 'var(--eq-ink-2)', marginLeft: 8 }}>
                {t('Zero edição de JSON · backup .equinox.orig.bak automático', 'Zero manual JSON · automatic .equinox.orig.bak backup')}
              </span>
            </div>
            <button
              className="eq-btn ghost sm"
              onClick={() => {
                setQuickstartDismissed(true);
                try { localStorage.setItem('equinox_quickstart_dismissed', '1'); } catch {}
              }}
            >
              {t('Ocultar', 'Dismiss')}
            </button>
          </div>
          <div className="eq-quickstart-steps">
            <div className={`eq-qs-step ${connectedCount > 0 ? 'done' : ''}`}>
              <span className="eq-qs-num">{connectedCount > 0 ? '✓' : '1'}</span>
              <div style={{ minWidth: 0 }}>
                <div style={{ fontWeight: 600, fontSize: 13 }}>
                  {t('Conectar suas IAs', 'Connect your AIs')} ({connectedCount}/3)
                </div>
                <div style={{ fontSize: 11.5, color: 'var(--eq-ink-2)' }}>
                  Claude, Codex & Antigravity
                </div>
              </div>
              <button className="eq-btn soft sm" onClick={() => onOpenSettings('connections')}>
                {connectedCount > 0 ? t('Gerenciar', 'Manage') : t('Conectar', 'Connect')}
              </button>
            </div>
            <div className={`eq-qs-step ${localReady ? 'done' : ''}`}>
              <span className="eq-qs-num">{localReady ? '✓' : '2'}</span>
              <div style={{ minWidth: 0 }}>
                <div style={{ fontWeight: 600, fontSize: 13 }}>
                  {t('Ativar GPU local ($0)', 'Enable local GPU ($0)')}
                </div>
                <div style={{ fontSize: 11.5, color: 'var(--eq-ink-2)' }}>
                  {localReady ? overview.engine.active_model : t('Comprime logs e micro-tarefas grátis', 'Compresses logs & micro-tasks free')}
                </div>
              </div>
              <button className="eq-btn soft sm" onClick={() => onOpenSettings('local')}>
                {localReady ? t('Ativa', 'Ready') : t('Ativar', 'Enable')}
              </button>
            </div>
          </div>
        </section>
      )}

      {/* 2. PRECISA DE VOCÊ AGORA — Urgências e divergências do Conselho SEMPRE acima de economia */}
      {agora && agora.blockers.length > 0 && (
        <section className="st-section" aria-label={t('Atenção imediata', 'Immediate attention')}>
          <div className="st-section-head">
            <span className="st-section-label">
              {t('Precisa de você agora', 'Needs your attention now')} ({agora.blockers.length})
            </span>
          </div>
          <div className="st-panel">
            {agora.blockers.map((b) => (
              <div
                key={b.id}
                className={`st-row eq-blocker-row ${b.kind === 'collision' ? '' : 'is-critical'}`}
              >
                <div className="st-row-left">
                  <div
                    className="st-row-icon"
                    style={{
                      background: b.kind === 'collision' ? 'var(--eq-amber-bg)' : 'var(--eq-red-bg)',
                      color: b.kind === 'collision' ? 'var(--eq-amber)' : 'var(--eq-red)',
                    }}
                  >
                    <ShieldAlert size={15} />
                  </div>
                  <div style={{ minWidth: 0 }}>
                    <div className="st-row-title">{t(b.title_pt, b.title_en || b.title_pt)}</div>
                    <div className="st-row-sub">{t(b.detail_pt, b.detail_en || b.detail_pt)}</div>
                  </div>
                </div>
                <button
                  className="eq-btn soft sm"
                  onClick={() => {
                    if (b.kind === 'collision') {
                      handleProtectCollision(b);
                    } else {
                      const match =
                        agora.projects.find((p) => b.project_key && projKey(p) === b.project_key) ??
                        agora.projects.find((p) => b.repo_path && p.repo_path === b.repo_path) ??
                        agora.projects.find((p) => p.project === b.project);
                      if (match) {
                        openProjectDrawer(match, b.kind === 'review' ? 'review' : 'summary');
                      }
                    }
                  }}
                >
                  {b.kind === 'collision'
                    ? t('Proteger arquivos', 'Protect files')
                    : b.kind === 'review'
                      ? t('Revisar em 10s', 'Review in 10s')
                      : t('Inspecionar', 'Inspect')}
                </button>
              </div>
            ))}
          </div>
        </section>
      )}

      {/* 3. ECONOMIA SIMPLES ESTILO APPLE — 2 números claros e honestos + 1 ação (zero jargão!) */}
      <section className="eq-savings-bar" aria-label={t('Resumo de economia', 'Savings summary')}>
        <div className="eq-savings-metric">
          <span className="eq-savings-label">{t('Economia estimada (30 dias)', 'Estimated savings (30 days)')}</span>
          <span className={`eq-savings-value ${savedMonthlyUsd >= 0 ? 'green' : ''}`}>
            {econStatus === 'loading'
              ? t('Calculando…', 'Calculating…')
              : econStatus === 'error'
                ? t('Indisponível', 'Unavailable')
                : fmtMoney(savedMonthlyUsd, currency, usdToBrl)}
          </span>
          <span className="eq-savings-hint">
            {t('Valor API evitado (GPU local + filtro) · energia descontada', 'API-equivalent offset (local GPU + filter) · power deducted')}
          </span>
        </div>

        <div className="eq-savings-metric">
          <span className="eq-savings-label">{t('Você ainda pode economizar', 'Potential additional savings')}</span>
          <span className="eq-savings-value">
            {econStatus === 'loading'
              ? t('Calculando…', 'Calculating…')
              : econStatus === 'error'
                ? '—'
                : potentialMoreUsd > 0
                  ? `+${fmtMoney(potentialMoreUsd, currency, usdToBrl)}${t('/mês', '/mo')}`
                  : t('No ponto ótimo', 'Optimized')}
          </span>
          <span className="eq-savings-hint" title={topOpportunity ? t(topOpportunity.title_pt, topOpportunity.title_en || topOpportunity.title_pt) : ''}>
            {econStatus === 'loading'
              ? t('Analisando assinaturas e consumo recente…', 'Analyzing plans and recent usage…')
              : econStatus === 'error'
                ? t('Não foi possível ler os dados financeiros agora.', 'Could not load financial data right now.')
                : topOpportunity
                  ? t(topOpportunity.title_pt, topOpportunity.title_en || topOpportunity.title_pt)
                  : t('Suas IAs e GPU local já estão operando em alta eficiência.', 'Your AIs and local GPU are running at high efficiency.')}
          </span>
        </div>

        <div className="eq-savings-actions">
          {econStatus === 'ready' && potentialMoreUsd > 0 && (
            <button
              className="eq-btn primary sm"
              onClick={() => {
                onNavigate('health');
                onOpenHealthDrawer(topOpportunity?.action_kind === 'gateway' ? 'gateway' : 'economics');
              }}
            >
              <Sparkles size={12} /> {t('Economizar mais', 'Save more')}
            </button>
          )}
          <button
            className="eq-btn ghost sm"
            onClick={() => {
              onNavigate('health');
              onOpenHealthDrawer('economics');
            }}
          >
            {t('Detalhes', 'Details')} <ArrowRight size={12} />
          </button>
        </div>
      </section>

      {/* 4. PAINEL UNIFICADO: TODOS OS PROJETOS × PROVIDERS EM PARALELO (Flight-Status Board) */}
      <section className="st-section">
        <div className="st-section-head" style={{ gap: 10, flexWrap: 'wrap' }}>
          <div style={{ display: 'flex', alignItems: 'center', gap: 10, minWidth: 0, flexWrap: 'wrap' }}>
            <span className="st-section-label" style={{ whiteSpace: 'nowrap' }}>
              {t('Projetos × IAs', 'Projects × AIs')} ({allProjects.length})
            </span>
            {allProjects.length > 1 && (
              <div className="eq-filter-pills" role="group" aria-label={t('Filtrar por status', 'Filter by status')}>
                <button
                  type="button"
                  className={`eq-filter-pill ${statusFilter === 'all' ? 'active' : ''}`}
                  onClick={() => setStatusFilter('all')}
                >
                  {t('Todos', 'All')}
                </button>
                <button
                  type="button"
                  className={`eq-filter-pill ${statusFilter === 'active' ? 'active' : ''}`}
                  onClick={() => setStatusFilter('active')}
                >
                  {t('Ativos', 'Active')} ({activeCount})
                </button>
                {attentionCount > 0 && (
                  <button
                    type="button"
                    className={`eq-filter-pill ${statusFilter === 'attention' ? 'active' : ''}`}
                    onClick={() => setStatusFilter('attention')}
                  >
                    {t('Atenção', 'Attention')} ({attentionCount})
                  </button>
                )}
              </div>
            )}
            {summarizing && (
              <span className="eq-pill gray" style={{ fontSize: 11 }}>
                {t('Atualizando resumos…', 'Updating summaries…')}
              </span>
            )}
          </div>
          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
            {allProjects.length > 3 && (
              <input
                className="eq-input"
                style={{ width: 176, padding: '5px 10px', fontSize: 12.5 }}
                placeholder={t('Filtrar projeto…', 'Filter project…')}
                value={projFilter}
                onChange={(e) => setProjFilter(e.target.value)}
                aria-label={t('Filtrar projetos', 'Filter projects')}
              />
            )}
            <button className="eq-btn ghost sm" onClick={() => onNavigate('flow')}>
              {t('Mapa de fluxo', 'Flow map')} <ArrowRight size={12} />
            </button>
          </div>
        </div>

        {visibleProjects.length === 0 ? (
          <div className="st-panel-pad" style={{ textAlign: 'center', padding: '36px 20px' }}>
            <div style={{ fontSize: 15, fontWeight: 600 }}>
              {statusFilter !== 'all' || queryNorm
                ? t('Nenhum projeto encontrado com este filtro', 'No matching projects for this filter')
                : t('Nenhum projeto ativo no momento', 'No active projects right now')}
            </div>
            <div style={{ fontSize: 13, color: 'var(--eq-ink-3)', marginTop: 4 }}>
              {statusFilter !== 'all' || queryNorm
                ? t('Limpe o filtro para ver todos os projetos sincronizados.', 'Clear the filter to view all synced projects.')
                : t('Assim que Claude, Codex ou Antigravity abrirem um repositório, o andamento em paralelo aparece aqui.', 'As soon as Claude, Codex, or Antigravity open a repo, live parallel lanes appear here.')}
            </div>
            {statusFilter !== 'all' || queryNorm ? (
              <button
                className="eq-btn soft sm"
                style={{ marginTop: 14 }}
                onClick={() => {
                  setStatusFilter('all');
                  setProjFilter('');
                }}
              >
                {t('Mostrar todos', 'Show all')}
              </button>
            ) : (
              <button
                className="eq-btn primary sm"
                style={{ marginTop: 14 }}
                onClick={() => onOpenSettings('connections')}
              >
                {t('Conectar minhas IAs', 'Connect my AIs')}
              </button>
            )}
          </div>
        ) : (
          <div className="eq-matrix">
            <div className="eq-matrix-head">
              <span>{t('Projeto', 'Project')}</span>
              <span>Claude</span>
              <span>Codex</span>
              <span>Antigravity</span>
              <span>{t('GPU Local', 'Local GPU')}</span>
              <span>{t('Conselho', 'Council')}</span>
            </div>

            {visibleProjects.map((p) => {
              const lanes = fallbackLanes(p);
              const key = projKey(p);
              const isBusyCouncil = councilBusyProject === key;
              return (
                <div
                  key={key}
                  className={`eq-matrix-row ${p.state === 'attention' ? 'is-attention' : ''}`}
                >
                  <div className="eq-matrix-proj">
                    <div className="eq-matrix-proj-top">
                      <button
                        type="button"
                        className="eq-matrix-proj-btn"
                        onClick={() => openProjectDrawer(p, 'summary')}
                        title={
                          p.repo_path ||
                          (p.project === 'Sessões gerais' ? t('Sessões gerais', 'General sessions') : p.project)
                        }
                      >
                        <span
                          className={`eq-dot ${
                            p.state === 'attention'
                              ? 'amber'
                              : p.state === 'working'
                                ? 'blue'
                                : p.state === 'handoff'
                                  ? 'green'
                                  : 'gray'
                          }`}
                        />
                        <FolderGit2 size={13} color="var(--eq-ink-3)" style={{ flexShrink: 0 }} />
                        <span className="eq-matrix-proj-name">
                          {p.project === 'Sessões gerais' ? t('Sessões gerais', 'General sessions') : p.project}
                        </span>
                      </button>
                      {p.dirty_files_count > 0 && (
                        <span className="mono" style={{ fontSize: 11, color: 'var(--eq-ink-2)', flexShrink: 0 }}>
                          {p.dirty_files_count === 1
                            ? t('1 arq.', '1 file')
                            : t(`${p.dirty_files_count} arq.`, `${p.dirty_files_count} files`)}
                        </span>
                      )}
                      {(p.has_obese_session || (p.context_health_pct ?? 0) >= 60) && (
                        <button
                          type="button"
                          className="eq-ctx-pill"
                          title={t(
                            'Alto volume acumulado nesta sessão: clique para gerar um Bastão limpo e rotacionar para outra IA.',
                            'High accumulated token usage in this session: click to create a clean Handoff to the coolest AI.'
                          )}
                          onClick={() => openCleanHandoffForProject(p)}
                        >
                          {t('Uso alto · Bastão', 'High usage · Handoff')}
                        </button>
                      )}
                    </div>
                    <div
                      className="eq-matrix-proj-sub"
                      title={t(p.headline_pt, p.headline_en || p.headline_pt)}
                      onClick={() => openProjectDrawer(p, 'summary')}
                    >
                      {t(p.headline_pt, p.headline_en || p.headline_pt)}
                    </div>
                  </div>

                  {lanes.map((lane) => (
                    <div
                      key={lane.provider}
                      title={
                        t(lane.detail_pt, lane.detail_en || lane.detail_pt) ||
                        translateLaneStatus(lane.status_pt)
                      }
                      style={{ minWidth: 0, cursor: 'pointer' }}
                      onClick={() => openProjectDrawer(p, 'summary')}
                    >
                      <span className={`eq-lane-chip ${lane.state}`}>
                        <span className="eq-lane-mob-label">{shortMobileLabel(lane.provider)}:</span>
                        {lane.state !== 'none' && <span className={`eq-lane-dot ${lane.state}`} />}
                        <span style={{ overflow: 'hidden', textOverflow: 'ellipsis' }}>
                          {translateLaneStatus(lane.status_pt)}
                        </span>
                      </span>
                    </div>
                  ))}

                  <div className="eq-row-actions">
                    {p.repo_path && (
                      <button
                        type="button"
                        className="eq-btn ghost sm eq-row-quick-btn"
                        style={{ padding: '5px 7px' }}
                        title={t('Passar bastão deste projeto para a IA com mais folga', 'Hand off this project to the coolest AI')}
                        aria-label={t(`Passar bastão de ${p.project}`, `Hand off ${p.project}`)}
                        onClick={() => openCleanHandoffForProject(p)}
                      >
                        <Send size={12} />
                      </button>
                    )}
                    <button
                      type="button"
                      className="eq-btn soft sm"
                      disabled={!p.repo_path || isBusyCouncil}
                      title={t(
                        'Pedir revisão adversarial independente entre 2 IAs diferentes do autor',
                        'Run independent read-only adversarial review across 2 peer AIs'
                      )}
                      onClick={() => handleRunCouncil(p, true)}
                    >
                      <ShieldCheck size={12} /> {isBusyCouncil ? t('Revisando…', 'Reviewing…') : t('Revisar', 'Review')}
                    </button>
                  </div>
                </div>
              );
            })}

            {!queryNorm && idleProjects.length > 0 && activeProjects.length > 0 && (
              <div className="eq-matrix-foot">
                <span>
                  {showIdleProjects
                    ? t(`Mostrando todos os ${allProjects.length} projetos`, `Showing all ${allProjects.length} projects`)
                    : t(`${idleProjects.length} projeto(s) sem atividade recente recolhido(s)`, `${idleProjects.length} idle project(s) collapsed`)}
                </span>
                <button
                  className="eq-btn ghost sm"
                  onClick={() => setShowIdleProjects((v) => !v)}
                >
                  {showIdleProjects ? t('Ocultar ociosos', 'Hide idle') : t(`Mostrar +${idleProjects.length}`, `Show +${idleProjects.length}`)}
                </button>
              </div>
            )}
          </div>
        )}
      </section>

      {/* 5. DISPONIBILIDADE DAS IAS (Compacta, humana, sem jargão de tokens) */}
      <section className="st-section">
        <div className="st-section-head">
          <span className="st-section-label">{t('Disponibilidade das suas IAs', 'AI availability')}</span>
          <button className="eq-btn ghost sm" onClick={() => onOpenSettings('connections')}>
            {t('Gerenciar conexões', 'Manage connections')} <ArrowRight size={12} />
          </button>
        </div>

        <div className="st-strip" style={{ marginBottom: 0 }}>
          {[
            {
              id: 'claude',
              name: 'Claude',
              connected: setup.claude_connected,
              pct: claudeQ?.usage_pct ?? 0,
              color: 'var(--eq-claude)',
              meta: claudeQ?.usage_pct && claudeQ.usage_pct >= 80 ? t('Poupe cota', 'Save quota') : setup.claude_connected ? t('Disponível', 'Available') : t('Desconectado', 'Disconnected'),
            },
            {
              id: 'codex',
              name: 'Codex',
              connected: setup.codex_connected,
              pct: codexQ?.usage_pct ?? 0,
              color: 'var(--eq-codex)',
              meta: codexQ?.usage_pct && codexQ.usage_pct >= 80 ? t('Poupe cota', 'Save quota') : setup.codex_connected ? t('Disponível', 'Available') : t('Desconectado', 'Disconnected'),
            },
            {
              id: 'gemini',
              name: 'Antigravity',
              connected: setup.gemini_connected,
              pct: geminiQ?.usage_pct ?? 0,
              color: 'var(--eq-gemini)',
              meta: geminiQ?.usage_pct && geminiQ.usage_pct >= 80 ? t('Poupe cota', 'Save quota') : setup.gemini_connected ? t('Disponível', 'Available') : t('Desconectado', 'Disconnected'),
            },
            {
              id: 'local',
              name: t('GPU Local', 'Local GPU'),
              connected: localReady,
              pct: localReady ? 100 : 0,
              color: 'var(--eq-local)',
              meta: localReady ? t('Ativa · $0', 'Ready · $0') : t('Em espera', 'Standby'),
            },
          ].map((eng) => (
            <div
              key={eng.id}
              className="st-strip-cell"
              style={{ padding: '11px 14px' }}
              onClick={() => onOpenSettings(eng.id === 'local' ? 'local' : 'connections')}
            >
              <div className="st-cell-top" style={{ marginBottom: 6 }}>
                <span className="st-cell-name" style={{ fontSize: 12.5 }}>
                  <span className={`eq-dot ${eng.connected ? 'green' : 'gray'}`} />
                  {eng.name}
                </span>
                <span className="st-cell-meta">{eng.meta}</span>
              </div>
              <div className="st-track">
                <div
                  className="st-track-fill"
                  style={{
                    width: `${eng.id === 'local' ? (eng.connected ? 100 : 0) : Math.max(eng.connected ? 6 : 0, Math.min(100, eng.pct))}%`,
                    background: eng.id !== 'local' && eng.pct >= 80 ? 'var(--eq-red)' : eng.color,
                  }}
                />
              </div>
            </div>
          ))}
        </div>
      </section>

      {/* =========================================================
          SLIDE-OVER EXECUTIVE PROJECT DRAWER (All technical depth lives cleanly here!)
          ========================================================= */}
      <Overlay
        open={Boolean(selectedProject)}
        onClose={() => setSelectedProjKey(null)}
        variant="drawer"
        ariaLabel={selectedProject?.project || t('Detalhes do projeto', 'Project details')}
      >
        {selectedProject && (
          <>
            <div className="st-drawer-head">
              <div style={{ minWidth: 0 }}>
                <h3 className="st-drawer-title">
                  {selectedProject.project === 'Sessões gerais'
                    ? t('Sessões gerais', 'General sessions')
                    : selectedProject.project}
                </h3>
                <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                  {selectedProject.providers.join(' · ')} · {t(selectedProject.state_label_pt, selectedProject.state === 'working' ? 'Active' : selectedProject.state === 'attention' ? 'Needs attention' : selectedProject.state === 'handoff' ? 'Handoff ready' : 'Idle')}
                </div>
              </div>
              <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setSelectedProjKey(null)}>
                <X size={14} />
              </button>
            </div>

            <div style={{ padding: '10px 20px', background: 'var(--eq-card)', borderBottom: '1px solid var(--eq-line)' }}>
              <div className="eq-seg">
                <button className={`eq-seg-btn ${drawerTab === 'summary' ? 'active' : ''}`} onClick={() => setDrawerTab('summary')}>
                  {t('Resumo & Bastão', 'Summary & Handoff')}
                </button>
                <button className={`eq-seg-btn ${drawerTab === 'review' ? 'active' : ''}`} onClick={() => setDrawerTab('review')}>
                  {t('Revisão 10s', '10s Review')}
                </button>
                <button className={`eq-seg-btn ${drawerTab === 'wiki' ? 'active' : ''}`} onClick={() => setDrawerTab('wiki')}>
                  Wiki ({wikiPages.length})
                </button>
                <button className={`eq-seg-btn ${drawerTab === 'codemap' ? 'active' : ''}`} onClick={() => setDrawerTab('codemap')}>
                  {t('Símbolos', 'Symbols')}
                </button>
              </div>
            </div>

            <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              {/* Zero-Terminal 1-Click Pre-Commit Guard Strip (for any Git repo) */}
              {selectedProject.repo_path && (
                <div
                  className="st-panel-pad"
                  style={{
                    padding: '10px 14px',
                    display: 'flex',
                    alignItems: 'center',
                    justifyContent: 'space-between',
                    gap: 10,
                    flexWrap: 'wrap',
                  }}
                >
                  <div style={{ display: 'flex', alignItems: 'center', gap: 8, minWidth: 0 }}>
                    <ShieldCheck
                      size={15}
                      color={guardStatus?.installed && guardStatus?.reachable ? 'var(--eq-green)' : 'var(--eq-ink-3)'}
                    />
                    <div style={{ minWidth: 0 }}>
                      <div style={{ fontSize: 12.5, fontWeight: 600, display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                        <span>Pre-commit Guard</span>
                        <span
                          className={`eq-pill ${
                            guardStatusState === 'checking'
                              ? 'blue'
                              : guardStatusState === 'error'
                                ? 'red'
                                : guardStatus?.installed && guardStatus?.reachable
                                  ? 'green'
                                  : guardStatus?.installed
                                    ? 'amber'
                                    : 'gray'
                          }`}
                        >
                          {guardStatusState === 'checking'
                            ? t('Verificando…', 'Checking…')
                            : guardStatusState === 'error'
                              ? t('Erro', 'Error')
                              : guardStatus?.installed && guardStatus?.reachable
                                ? t('Ativo ($0)', 'Active ($0)')
                                : guardStatus?.installed
                                  ? t('Inalcançável', 'Unreachable')
                                  : t('Inativo', 'Off')}
                        </span>
                      </div>
                      <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                        {t(
                          'Bloqueia segredos, SQL sem WHERE e .skip/.only antes do commit (0 tokens).',
                          'Blocks added secrets, unguarded SQL, and .skip/.only before commit (0 tokens).'
                        )}
                      </div>
                    </div>
                  </div>
                  <div style={{ display: 'flex', gap: 6, flexShrink: 0 }}>
                    {guardStatusState === 'error' && selectedProject.repo_path && (
                      <button
                        type="button"
                        className="eq-btn ghost sm"
                        disabled={guardBusy}
                        onClick={() => fetchGuardStatusForRepo(projKey(selectedProject), selectedProject.repo_path!)}
                      >
                        {t('Tentar de novo', 'Retry')}
                      </button>
                    )}
                    <button
                      type="button"
                      className="eq-btn ghost sm"
                      disabled={guardBusy}
                      onClick={handleQuickGuardScan}
                    >
                      {t('Escanear', 'Scan')}
                    </button>
                    <button
                      type="button"
                      className={`eq-btn sm ${guardStatus?.installed && guardStatus?.reachable ? 'soft' : 'primary'}`}
                      disabled={guardBusy || guardStatusState !== 'ready' || !guardStatus}
                      onClick={handleToggleGuardHook}
                    >
                      {guardStatus?.installed && guardStatus?.reachable
                        ? t('Desativar', 'Disable')
                        : t('Ativar Guard', 'Enable Guard')}
                    </button>
                  </div>
                </div>
              )}

              {/* Explainable Guard Scan Results Card (shown inline right after 1-click Scan!) */}
              {guardReport && (
                <div
                  className="st-panel-pad"
                  style={{
                    padding: '11px 14px',
                    borderLeft: `3px solid ${guardReport.passed ? 'var(--eq-green)' : 'var(--eq-red)'}`,
                    display: 'flex',
                    flexDirection: 'column',
                    gap: 8,
                  }}
                >
                  <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                      <span className={`eq-pill ${guardReport.passed ? 'green' : 'red'}`}>
                        {guardReport.passed ? 'GUARD PASS' : 'GUARD BLOCKED'}
                      </span>
                      <span className={`eq-pill ${guardReport.coverage_complete ? 'gray' : 'amber'}`}>
                        {guardReport.coverage_complete
                          ? t('Cobertura completa', 'Complete coverage')
                          : t('Cobertura parcial', 'Partial coverage')}
                      </span>
                      <span style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                        {guardReport.files_scanned} {t('arq.', 'file(s)')}
                      </span>
                    </div>
                    <button
                      type="button"
                      className="st-icon-btn"
                      style={{ width: 24, height: 24 }}
                      aria-label={t('Fechar resultado', 'Dismiss scan result')}
                      onClick={() => setGuardReport(null)}
                    >
                      <X size={12} />
                    </button>
                  </div>
                  {guardReport.risks.length > 0 && (
                    <div style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
                      {guardReport.risks.map((r, idx) => (
                        <div key={idx} style={{ fontSize: 12, color: 'var(--eq-red)' }}>! {r}</div>
                      ))}
                    </div>
                  )}
                  {guardReport.warnings.length > 0 && (
                    <div style={{ display: 'flex', flexDirection: 'column', gap: 3 }}>
                      {guardReport.warnings.map((w, idx) => (
                        <div key={idx} style={{ fontSize: 11.5, color: 'var(--eq-amber)' }}>• {w}</div>
                      ))}
                    </div>
                  )}
                  {guardReport.passed && guardReport.risks.length === 0 && guardReport.warnings.length === 0 && (
                    <div style={{ fontSize: 12, color: 'var(--eq-ink-2)' }}>
                      {t('Nenhum segredo, SQL destrutiva ou enfraquecimento de teste encontrado.', 'No secrets, destructive SQL, or test-weakening patterns detected.')}
                    </div>
                  )}
                </div>
              )}

              {/* TAB A: RESUMO & BASTÃO */}
              {drawerTab === 'summary' && (
                <>
                  <div className="st-panel-pad">
                    <div style={{ fontSize: 15, fontWeight: 600 }}>
                      {t(
                        selectedProject.headline_pt,
                        selectedProject.state === 'attention'
                          ? `${selectedProject.project} needs attention`
                          : selectedProject.state === 'handoff'
                            ? `${selectedProject.project} — handoff ready`
                            : `${selectedProject.project} — ${selectedProject.providers.join(', ')} active`
                      )}
                    </div>
                    <div style={{ fontSize: 13, color: 'var(--eq-ink-2)', marginTop: 4 }}>
                      {t(
                        selectedProject.status_pt,
                        `${selectedProject.sessions.length} live session(s) · ${selectedProject.recent_deliveries.length} local GPU delivery(ies)`
                      )}
                    </div>
                    {selectedProject.repo_path && (
                      <div className="mono" style={{ fontSize: 11.5, color: 'var(--eq-ink-3)', marginTop: 8 }}>
                        {selectedProject.repo_path}
                      </div>
                    )}
                  </div>

                  {selectedProject.pending_handoff && (
                    <div className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                      <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 8 }}>
                        <span className="st-section-label">
                          {t('Bastão', 'Handoff')} ({selectedProject.pending_handoff.source_provider} → {selectedProject.pending_handoff.target_provider})
                        </span>
                        <button
                          className="eq-btn primary sm"
                          onClick={() => handleClaimHandoff(selectedProject.pending_handoff!.id)}
                        >
                          <Copy size={12} /> {t('Copiar retomada', 'Copy resume prompt')}
                        </button>
                      </div>
                      <pre className="eq-code-box" style={{ maxHeight: 220 }}>
                        {selectedProject.pending_handoff.pending_next_steps}
                      </pre>
                    </div>
                  )}

                  {selectedProject.sessions.length > 0 && (
                    <div className="st-panel">
                      {selectedProject.sessions.map((s) => (
                        <div key={s.id} className="st-row">
                          <div style={{ minWidth: 0 }}>
                            <div className="st-row-title">
                              {s.provider} · {s.state_reason}
                            </div>
                            <div className="st-row-sub st-clamp-2">{s.title}</div>
                          </div>
                          {s.obese && <span className="eq-pill amber">Pesada</span>}
                        </div>
                      ))}
                    </div>
                  )}

                  {selectedProject.recent_deliveries.length > 0 && (
                    <div className="st-panel">
                      {selectedProject.recent_deliveries.map((wo) => (
                        <div key={wo.id} className="st-row">
                          <div style={{ minWidth: 0 }}>
                            <div className="st-row-title">{wo.title}</div>
                            <div className="st-row-sub">
                              {wo.assigned_engine} · {fmtTime(wo.created_at)}
                              {wo.frontier_tokens_saved > 0 ? ` · ~${fmtTokens(wo.frontier_tokens_saved)} tok` : ''}
                            </div>
                          </div>
                          <span className="eq-pill green">{wo.status}</span>
                        </div>
                      ))}
                    </div>
                  )}
                </>
              )}

              {/* TAB B: CONSELHO ADVERSARIAL & REVISÃO EXECUTIVA */}
              {drawerTab === 'review' && (
                <>
                  {selectedProject.repo_path ? (
                    <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                      <button
                        className="eq-btn primary sm"
                        disabled={busyDrawer === 'rev_council'}
                        onClick={() => handleRunCouncil(selectedProject, false)}
                      >
                        <ShieldCheck size={13} />{' '}
                        {busyDrawer === 'rev_council'
                          ? t('Consultando pares…', 'Consulting peers…')
                          : t('Conselho Adversarial (2 IAs)', 'Adversarial Council (2 AIs)')}
                      </button>
                      <button
                        className="eq-btn soft sm"
                        disabled={busyDrawer === 'rev_local'}
                        onClick={() => handleGenerateReview('local')}
                      >
                        {busyDrawer === 'rev_local' ? t('Revisando…', 'Reviewing…') : t('GPU local ($0)', 'Local GPU ($0)')}
                      </button>
                      <button
                        className="eq-btn soft sm"
                        disabled={busyDrawer === 'rev_codex'}
                        onClick={() => handleGenerateReview('codex')}
                      >
                        {busyDrawer === 'rev_codex' ? t('Rodando…', 'Running…') : t('Só Codex', 'Codex only')}
                      </button>
                    </div>
                  ) : (
                    <div className="eq-empty">
                      {t('Caminho do repositório indisponível para este card.', 'Repository path unavailable for this card.')}
                    </div>
                  )}

                  {councilResult && (
                    <div className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
                      <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                        <span className="st-section-label">
                          {t(
                            `Votos isolados (somente leitura) · ${councilResult.coverage_pct ?? 100}% do diff`,
                            `Isolated votes (read-only) · ${councilResult.coverage_pct ?? 100}% of diff`
                          )}
                        </span>
                        <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                          {councilResult.deduplicated && (
                            <span className="eq-pill gray">{t('Cache 10m ($0)', '10m Cache ($0)')}</span>
                          )}
                          {councilResult.notified_author && (
                            <span className="eq-pill blue">{t('Autor avisado na Inbox', 'Author notified in Inbox')}</span>
                          )}
                        </div>
                      </div>
                      <div className="eq-council-votes">
                        {councilResult.votes.map((v) => (
                          <span
                            key={v.reviewer}
                            className={`eq-pill ${
                              v.verdict === 'safe' ? 'green' : v.verdict === 'blocker' ? 'red' : 'amber'
                            }`}
                          >
                            {v.reviewer}: {v.verdict} ({(v.duration_ms / 1000).toFixed(1)}s)
                          </span>
                        ))}
                      </div>
                    </div>
                  )}

                  {liveReview ? (
                    <div className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
                      <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 8 }}>
                        <span
                          className={`eq-pill ${
                            liveReview.verdict === 'safe'
                              ? 'green'
                              : liveReview.verdict === 'blocker'
                                ? 'red'
                                : 'amber'
                          }`}
                        >
                          {liveReview.verdict === 'safe'
                            ? t('Seguro para avançar', 'Safe to ship')
                            : liveReview.verdict === 'blocker'
                              ? t('Bloqueador detectado', 'Blocker detected')
                              : t('Conferir riscos', 'Check risks')}
                        </span>
                        <span className="mono" style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                          {liveReview.files_changed} {t('arq.', 'files')} · +{liveReview.lines_added}/-{liveReview.lines_removed}
                        </span>
                      </div>

                      <div style={{ fontSize: 15, fontWeight: 600 }}>{liveReview.headline_pt}</div>

                      {liveReview.changes_pt.length > 0 && (
                        <div>
                          <div className="st-section-label" style={{ marginBottom: 6 }}>
                            {t('O que mudou', 'What changed')}
                          </div>
                          {liveReview.changes_pt.map((c, i) => (
                            <div key={i} style={{ fontSize: 13, marginBottom: 4 }}>• {c}</div>
                          ))}
                        </div>
                      )}

                      {liveReview.risks_pt.length > 0 && (
                        <div style={{ padding: '10px 12px', borderRadius: 10, background: 'var(--eq-amber-bg)' }}>
                          <div className="st-section-label" style={{ color: 'var(--eq-amber)', marginBottom: 4 }}>
                            {t('Pontos de atenção', 'Watchpoints')}
                          </div>
                          {liveReview.risks_pt.map((r, i) => (
                            <div key={i} style={{ fontSize: 12.5, color: 'var(--eq-ink-1)', marginBottom: 3 }}>! {r}</div>
                          ))}
                        </div>
                      )}

                      <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, flexWrap: 'wrap' }}>
                        {!liveReview.approved && liveReview.verdict !== 'safe' && (
                          <button
                            className="eq-btn soft sm"
                            disabled={busyDrawer === 'req_fix'}
                            onClick={() => handleRequestFix(liveReview.id)}
                          >
                            <Send size={12} />{' '}
                            {busyDrawer === 'req_fix'
                              ? t('Enviando…', 'Sending…')
                              : t('Pedir correção ao autor', 'Request fix from author')}
                          </button>
                        )}
                        {liveReview.approved ? (
                          <span className="eq-pill green"><Check size={12} /> {t('Aprovado', 'Approved')}</span>
                        ) : (
                          <button className="eq-btn primary sm" onClick={() => handleApproveReview(liveReview.id)}>
                            <Check size={12} /> {t('Aprovar entrega', 'Approve delivery')}
                          </button>
                        )}
                      </div>
                    </div>
                  ) : (
                    <div className="eq-empty">
                      {t(
                        'Clique em "Conselho Adversarial (2 IAs)" para obter uma revisão independente e isolada (somente leitura) antes de commitar.',
                        'Click "Adversarial Council (2 AIs)" for an independent, read-only peer review before committing.'
                      )}
                    </div>
                  )}
                </>
              )}

              {/* TAB C: KARPATHY LLM WIKI (.equinox/wiki/) */}
              {drawerTab === 'wiki' && (
                <>
                  <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 8 }}>
                    <span style={{ fontSize: 12.5, color: 'var(--eq-ink-2)' }}>
                      {t('Wiki viva em', 'Living wiki in')} <span className="mono">.equinox/wiki/</span>{' '}
                      {t('mantida pela GPU local para todas as IAs.', 'maintained by your local GPU for all AIs.')}
                    </span>
                    {selectedProject.repo_path && (
                      <button
                        className="eq-btn primary sm"
                        disabled={busyDrawer === 'wiki'}
                        onClick={handleCompileWiki}
                      >
                        <BookOpen size={12} /> {busyDrawer === 'wiki' ? t('Compilando…', 'Compiling…') : t('Compilar Wiki', 'Compile Wiki')}
                      </button>
                    )}
                  </div>

                  {wikiPages.length > 0 ? (
                    <>
                      <div className="eq-seg" style={{ flexWrap: 'wrap' }}>
                        {wikiPages.map((pg) => (
                          <button
                            key={pg.name}
                            className={`eq-seg-btn ${activeWikiPage === pg.name ? 'active' : ''}`}
                            onClick={() => setActiveWikiPage(pg.name)}
                          >
                            {pg.name}
                          </button>
                        ))}
                      </div>
                      <pre className="eq-code-box" style={{ maxHeight: 420 }}>
                        {wikiPages.find((p) => p.name === activeWikiPage)?.content || ''}
                      </pre>
                    </>
                  ) : (
                    <div className="eq-empty">
                      {t(
                        'Este projeto ainda não tem LLM Wiki compilada. Clique em "Compilar Wiki" para gerar `index.md`, `architecture.md`, `decisions.md`, `gotchas.md` e `log.md`.',
                        'This project has no compiled LLM Wiki yet. Click "Compile Wiki" to generate `index.md`, `architecture.md`, `decisions.md`, `gotchas.md`, and `log.md`.'
                      )}
                    </div>
                  )}
                </>
              )}

              {/* TAB D: SERENA-STYLE SEMANTIC CODE MAP */}
              {drawerTab === 'codemap' && (
                <>
                  {selectedProject.repo_path ? (
                    <>
                      <div style={{ display: 'flex', gap: 8 }}>
                        <form onSubmit={handleSearchSymbol} style={{ display: 'flex', gap: 8, flex: 1 }}>
                          <input
                            className="eq-input mono"
                            placeholder={t('Buscar função, struct ou rota (ex: compute_)', 'Search function, struct, or route (e.g. compute_)')}
                            value={symQuery}
                            onChange={(e) => setSymQuery(e.target.value)}
                          />
                          <button className="eq-btn primary sm" type="submit" disabled={busyDrawer === 'sym'}>
                            <Search size={12} /> {t('Buscar', 'Search')}
                          </button>
                        </form>
                        <button className="eq-btn soft sm" onClick={handleBuildCodeMap} disabled={busyDrawer === 'map'}>
                          <Code2 size={12} /> {busyDrawer === 'map' ? '…' : t('Gerar map.md', 'Generate map.md')}
                        </button>
                      </div>

                      {symHits.length > 0 && (
                        <div className="st-panel">
                          {symHits.map((h, i) => (
                            <div key={i} className="st-row" style={{ flexDirection: 'column', alignItems: 'stretch', gap: 6 }}>
                              <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                                <strong className="mono" style={{ fontSize: 12.5 }}>{h.file}:{h.line}</strong>
                                <span className="eq-pill gray">{h.kind}</span>
                              </div>
                              {h.snippet && <pre className="eq-code-box">{h.snippet}</pre>}
                            </div>
                          ))}
                        </div>
                      )}

                      {codeMap && (
                        <div className="st-panel-pad">
                          <div style={{ fontSize: 12.5, color: 'var(--eq-green)', marginBottom: 8 }}>
                            {t('Salvo em', 'Saved to')} <span className="mono">{codeMap.map_path}</span> ({codeMap.files_scanned} {t('arq.', 'files')} · {codeMap.symbols_indexed} {t('símbolos', 'symbols')} · {codeMap.duration_ms}ms)
                          </div>
                          <pre className="eq-code-box" style={{ maxHeight: 320 }}>{codeMap.markdown_preview}</pre>
                        </div>
                      )}
                    </>
                  ) : (
                    <div className="eq-empty">
                      {t('Caminho do repositório não disponível.', 'Repository path unavailable.')}
                    </div>
                  )}
                </>
              )}
            </div>
          </>
        )}
      </Overlay>

      {/* MODAL: Ask All AIs */}
      <Overlay
        open={askOpen}
        onClose={() => setAskOpen(false)}
        variant="modal"
        ariaLabel={t('Perguntar às suas IAs', 'Ask your AIs')}
      >
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">{t('Perguntar às suas IAs', 'Ask your AIs')}</h3>
              <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setAskOpen(false)}>
                <X size={14} />
              </button>
            </div>
            <div style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 12, overflowY: 'auto' }}>
              <div className="eq-seg" style={{ alignSelf: 'flex-start' }}>
                {(['auto', 'local', 'claude', 'codex', 'gemini'] as const).map((m) => (
                  <button
                    key={m}
                    type="button"
                    className={`eq-seg-btn ${askMode === m ? 'active' : ''}`}
                    onClick={() => setAskMode(m)}
                  >
                    {m === 'auto'
                      ? t('Automático', 'Auto')
                      : m === 'local'
                        ? t('GPU Local', 'Local GPU')
                        : m === 'gemini'
                          ? 'Antigravity'
                          : m[0].toUpperCase() + m.slice(1)}
                  </button>
                ))}
              </div>
              {chatMsgs.length > 0 && (
                <div style={{ maxHeight: 260, overflowY: 'auto', display: 'flex', flexDirection: 'column', gap: 8 }}>
                  {chatMsgs.slice(-6).map((msg) => (
                    <div
                      key={msg.id}
                      style={{
                        alignSelf: msg.role === 'user' ? 'flex-end' : 'flex-start',
                        maxWidth: '88%',
                        padding: '9px 12px',
                        borderRadius: 11,
                        fontSize: 13,
                        background: msg.role === 'user' ? 'var(--eq-btn-primary-bg)' : 'var(--eq-subtle)',
                        color: msg.role === 'user' ? 'var(--eq-btn-primary-ink)' : 'var(--eq-ink-1)',
                        whiteSpace: 'pre-wrap',
                      }}
                    >
                      {msg.content}
                    </div>
                  ))}
                </div>
              )}
              <form
                onSubmit={handleAsk}
                onKeyDown={(e) => {
                  if ((e.metaKey || e.ctrlKey) && e.key === 'Enter' && !asking && askPrompt.trim()) {
                    e.preventDefault();
                    e.currentTarget.requestSubmit();
                  }
                }}
                style={{ display: 'flex', gap: 8 }}
              >
                <input
                  className="eq-input"
                  placeholder={t('Peça uma explicação, revisão ou ideia… (⌘↵ envia)', 'Ask for an explanation, review, or idea… (⌘↵ sends)')}
                  value={askPrompt}
                  onChange={(e) => setAskPrompt(e.target.value)}
                  data-autofocus
                />
                <button className="eq-btn primary" type="submit" disabled={asking}>
                  <Send size={13} /> {asking ? '…' : t('Enviar', 'Send')}
                </button>
              </form>
            </div>
      </Overlay>

      {/* MODAL: Capture Session Handoff */}
      <Overlay
        open={handoffOpen}
        onClose={closeHandoffModal}
        variant="modal"
        ariaLabel={t('Passar o bastão', 'Hand off session')}
      >
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">{t('Passar o bastão para outra IA', 'Hand off session to another AI')}</h3>
              <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={closeHandoffModal}>
                <X size={14} />
              </button>
            </div>
            <form
              onSubmit={handleSaveHandoff}
              onKeyDown={(e) => {
                if ((e.metaKey || e.ctrlKey) && e.key === 'Enter' && !savingHf) {
                  e.preventDefault();
                  e.currentTarget.requestSubmit();
                }
              }}
              style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 10 }}
            >
              <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 8 }}>
                <input
                  className="eq-input"
                  placeholder={t('Projeto (ex: Equinox)', 'Project (e.g. Equinox)')}
                  value={hfProj}
                  onChange={(e) => {
                    setHfProj(e.target.value);
                    setHfSessionId(undefined);
                  }}
                  required
                />
                <input
                  className="eq-input mono"
                  placeholder={t('Pasta do repo', 'Repository path')}
                  value={hfRepo}
                  onChange={(e) => {
                    setHfRepo(e.target.value);
                    setHfSessionId(undefined);
                  }}
                  required
                />
              </div>
              <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 8 }}>
                <select
                  className="eq-input"
                  value={hfFrom}
                  onChange={(e) => {
                    setHfFrom(e.target.value);
                    setHfSessionId(undefined);
                  }}
                >
                  <option value="claude">{t('Saindo de: Claude', 'From: Claude')}</option>
                  <option value="codex">{t('Saindo de: Codex', 'From: Codex')}</option>
                  <option value="gemini">{t('Saindo de: Antigravity', 'From: Antigravity')}</option>
                </select>
                <select className="eq-input" value={hfTo} onChange={(e) => setHfTo(e.target.value)}>
                  <option value="codex">{t('Continuar em: Codex', 'Continue on: Codex')}</option>
                  <option value="claude">{t('Continuar em: Claude', 'Continue on: Claude')}</option>
                  <option value="gemini">{t('Continuar em: Antigravity', 'Continue on: Antigravity')}</option>
                  <option value="any">{t('Qualquer IA', 'Any AI')}</option>
                </select>
              </div>
              <input
                className="eq-input"
                placeholder={t('Título curto do progresso', 'Short progress summary')}
                value={hfDone}
                onChange={(e) => setHfDone(e.target.value)}
              />
              <textarea
                className="eq-textarea"
                placeholder={t('Próximo passo exato para a outra IA', 'Exact next step for the receiving AI')}
                value={hfNext}
                onChange={(e) => setHfNext(e.target.value)}
              />
              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                <button type="button" className="eq-btn soft" onClick={closeHandoffModal}>
                  {t('Cancelar', 'Cancel')}
                </button>
                <button type="submit" className="eq-btn primary" disabled={savingHf}>
                  <Check size={13} /> {savingHf ? t('Salvando…', 'Saving…') : t('Salvar bastão (⌘↵)', 'Save handoff (⌘↵)')}
                </button>
              </div>
            </form>
      </Overlay>
    </div>
  );
}
