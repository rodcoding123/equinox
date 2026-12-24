import { useEffect, useMemo, useRef, useState } from 'react';
import {
  ArrowRight,
  BookOpen,
  Check,
  Code2,
  Copy,
  MessageSquare,
  Search,
  Send,
  ShieldCheck,
  X,
} from 'lucide-react';
import {
  AdaptiveDashboard,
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
  LiveTopologySnapshot,
  OverviewPayload,
  ProjectPulse,
  ProviderLanePulse,
  ReviewCard,
  SavingsOpportunity,
  SetupStatus,
  WikiPage,
} from '../api';
import type { CoordinateIntent, ShowToastFn } from '../App';
import { fetchCached, getCached, invalidateCachedPrefix, setCached } from '../cache';
import { Overlay } from '../components/Overlay';
import { useLocale } from '../i18n';
import {
  buildNeeds,
  isProviderQuotaExhausted,
  laneView,
  matchesProjectScope,
  NeedCard,
  nextAi,
  normalizeProviderId,
  normalizeRepoKey,
  pickBestAvailableProvider,
  platformCopyShortcut,
  ProjectScope,
  providerName,
  QUOTA_EXHAUSTED_PCT,
  resolveProviderQuotaSnapshot,
  savedUsd,
} from '../selectors';
import type { HealthDrawer } from './HealthView';

interface Props {
  overview: OverviewPayload;
  setup: SetupStatus;
  topology?: LiveTopologySnapshot | null;
  refreshTick: number;
  projectScope?: ProjectScope | null;
  onClearProjectScope?: () => void;
  requestedHandoffOpen?: boolean;
  onClearRequestedHandoff?: () => void;
  onNavigate: (tab: 'now' | 'flow' | 'health') => void;
  onCoordinateCollision?: (intent: CoordinateIntent) => void;
  onOpenSettings: (section?: 'connections' | 'local' | 'memory' | 'rules' | 'remote') => void;
  onOpenHealthDrawer: (drawer: Exclude<HealthDrawer, null>) => void;
  onRefresh: () => void;
  onToast: ShowToastFn;
}

function PhaseDisc({
  pct,
  connected,
  estimated = false,
}: {
  pct: number | null | undefined;
  connected: boolean;
  estimated?: boolean;
}) {
  if (!connected) {
    return <span className="eq-phase" style={{ '--p': 0 } as React.CSSProperties} aria-hidden="true" />;
  }
  const p = Math.max(0, Math.min(100, Math.round(pct ?? 0)));
  // M14-09 + P1-01/02: Unified 98% exhaustion threshold across PhaseDisc & all quota guards!
  const cls = estimated ? '' : p >= QUOTA_EXHAUSTED_PCT ? 'out' : p >= 80 ? 'low' : '';
  return <span className={`eq-phase ${cls}`} style={{ '--p': p } as React.CSSProperties} aria-hidden="true" />;
}

export function NowView({
  overview,
  setup,
  topology: topologyProp,
  refreshTick,
  projectScope,
  onClearProjectScope,
  requestedHandoffOpen,
  onClearRequestedHandoff,
  onNavigate,
  onCoordinateCollision,
  onOpenSettings,
  onOpenHealthDrawer,
  onRefresh,
  onToast,
}: Props) {
  const { locale, t, tn } = useLocale();
  const [agora, setAgora] = useState<AgoraSnapshot | null>(() => getCached('agora'));
  const [topologyState, setTopology] = useState<LiveTopologySnapshot | null>(() => getCached('topology'));
  const topology = topologyState ?? topologyProp ?? null;
  const [lastSavedHandoff, setLastSavedHandoff] = useState<{
    projectKey: string;
    target: string;
    prompt: string;
  } | null>(null);
  const [hfServerPreview, setHfServerPreview] = useState<{
    repoKey: string;
    sessionId: string | undefined;
    prompt: string;
    branch: string | null;
    dirtyCount: number;
  } | null>(null);
  const [hfPreviewLoading, setHfPreviewLoading] = useState(false);
  const [hfPreviewError, setHfPreviewError] = useState<string | null>(null);
  const hfPreviewSeqRef = useRef(0);
  const handoffModalGenRef = useRef(0);
  const [econ, setEcon] = useState<EconomicsReport | null>(() => getCached('economics:30'));
  const [adaptive, setAdaptive] = useState<AdaptiveDashboard | null>(() => getCached('adaptive'));
  const [econStatus, setEconStatus] = useState<'loading' | 'ready' | 'error'>(() =>
    getCached('economics:30') ? 'ready' : 'loading'
  );
  const [quickstartDismissed, setQuickstartDismissed] = useState<boolean>(() => {
    try {
      return localStorage.getItem('equinox_quickstart_dismissed') === '1';
    } catch {
      return false;
    }
  });
  const [qsActivatingHooks, setQsActivatingHooks] = useState(false);
  const autoSummarizedRef = useRef(false);

  // Project Drawer & M11-03 Operation-ID Ownership
  const [selectedProjKey, setSelectedProjKey] = useState<string | null>(null);
  const activeProjKeyRef = useRef<string | null>(null);
  useEffect(() => {
    activeProjKeyRef.current = selectedProjKey;
  }, [selectedProjKey]);

  const [drawerTab, setDrawerTab] = useState<'summary' | 'review' | 'wiki' | 'codemap'>('summary');
  const [activeBlocker, setActiveBlocker] = useState<AgoraBlocker | null>(null);
  const [wikiPages, setWikiPages] = useState<WikiPage[]>([]);
  const [activeWikiPage, setActiveWikiPage] = useState<string>('index.md');
  const [codeMap, setCodeMap] = useState<CodeMapSummary | null>(null);
  const [symQuery, setSymQuery] = useState('');
  const [symHits, setSymHits] = useState<CodeSymbol[]>([]);
  // M12-09: Per-(projectKey:kind) concurrent operation map so Review, Notes, CodeMap & Guard never clobber each other!
  const [drawerOps, setDrawerOps] = useState<Record<string, number>>({});
  const nextOpIdRef = useRef(0);

  const [liveReview, setLiveReview] = useState<ReviewCard | null>(null);
  const [councilResult, setCouncilResult] = useState<CouncilReviewResult | null>(null);
  const [guardStatus, setGuardStatus] = useState<GuardHookStatus | null>(null);
  const [guardStatusState, setGuardStatusState] = useState<'idle' | 'checking' | 'ready' | 'error'>('idle');
  const [guardReport, setGuardReport] = useState<GuardReport | null>(null);
  const wikiReqGenRef = useRef(0);
  const guardStatusGenRef = useRef(0);
  const guardScanGenRef = useRef(0);

  // Linked card -> row hover + filters + quiet projects (persisted across tab switches via sessionStorage — P1-09)
  const [hoveredNeedProjKey, setHoveredNeedProjKey] = useState<string | null>(null);
  const [projFilter, setProjFilter] = useState(() => {
    try {
      return sessionStorage.getItem('eqx:now:filter') || '';
    } catch {
      return '';
    }
  });
  const [showIdleProjects, setShowIdleProjects] = useState(() => {
    try {
      return sessionStorage.getItem('eqx:now:idle') === '1';
    } catch {
      return false;
    }
  });
  useEffect(() => {
    try {
      if (projFilter) sessionStorage.setItem('eqx:now:filter', projFilter);
      else sessionStorage.removeItem('eqx:now:filter');
    } catch {
      /* ignore */
    }
  }, [projFilter]);
  useEffect(() => {
    try {
      if (showIdleProjects) sessionStorage.setItem('eqx:now:idle', '1');
      else sessionStorage.removeItem('eqx:now:idle');
    } catch {
      /* ignore */
    }
  }, [showIdleProjects]);

  // In-place Overlays (Savings Drawer, More Needs Drawer, Ask Modal, Prefilled Handoff Form)
  const [savingsDrawerOpen, setSavingsDrawerOpen] = useState(false);
  const [moreNeedsOpen, setMoreNeedsOpen] = useState(false);
  const [askOpen, setAskOpen] = useState(false);
  const [askMode, setAskMode] = useState<'auto' | 'local' | 'claude' | 'codex' | 'gemini'>('auto');
  const [askPrompt, setAskPrompt] = useState('');
  const [chatMsgs, setChatMsgs] = useState<ChatMessage[]>([]);
  const [asking, setAsking] = useState(false);

  const [handoffOpen, setHandoffOpen] = useState(false);
  const [hfPreviewOpen, setHfPreviewOpen] = useState(false);
  const [copyFallback, setCopyFallback] = useState<{ title: string; text: string } | null>(null);
  const copyFallbackRef = useRef<HTMLTextAreaElement>(null);
  const [hfProj, setHfProj] = useState('');
  const [hfRepo, setHfRepo] = useState('');
  const [hfFrom, setHfFrom] = useState<'claude' | 'codex' | 'gemini'>('claude');
  const [hfTo, setHfTo] = useState<'claude' | 'codex' | 'gemini' | 'any'>('codex');
  const [hfSessionId, setHfSessionId] = useState<string | undefined>(undefined);
  const [hfDone, setHfDone] = useState('');
  const [hfNext, setHfNext] = useState('');
  const [savingHf, setSavingHf] = useState(false);

  // Fetch generation guards
  const agoraGenRef = useRef(0);
  const econGenRef = useRef(0);
  const topoGenRef = useRef(0);
  const lastRefreshTickRef = useRef(refreshTick);

  useEffect(() => {
    const isActualRefresh = refreshTick !== lastRefreshTickRef.current;
    lastRefreshTickRef.current = refreshTick;
    const aGen = ++agoraGenRef.current;
    const eGen = ++econGenRef.current;
    const tGen = ++topoGenRef.current;

    fetchCached('agora', () => api.agoraGet(), { maxAgeMs: 25_000, force: isActualRefresh })
      .then((snap) => {
        if (agoraGenRef.current !== aGen) return;
        setAgora(snap);
        const nowMs = Date.now();
        const lastSum = (window as unknown as { __eqxLastAgoraSumAt?: number }).__eqxLastAgoraSumAt ?? 0;
        if (snap.needs_gpu_summary && !autoSummarizedRef.current && nowMs - lastSum > 120_000) {
          autoSummarizedRef.current = true;
          (window as unknown as { __eqxLastAgoraSumAt?: number }).__eqxLastAgoraSumAt = nowMs;
          api
            .agoraSummarize()
            .then((s) => {
              if (agoraGenRef.current !== aGen) return;
              setCached('agora', s);
              setAgora(s);
            })
            .catch(() => {});
        }
      })
      .catch(() => {});

    fetchCached('topology', () => api.orchestratorTopology(), { maxAgeMs: 30_000, force: isActualRefresh })
      .then((tp) => {
        if (topoGenRef.current !== tGen) return;
        setTopology(tp);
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

    fetchCached('adaptive', () => api.adaptiveDashboard(), { maxAgeMs: 45_000, force: isActualRefresh })
      .then((ad) => {
        if (econGenRef.current !== eGen) return;
        setAdaptive(ad);
      })
      .catch(() => {});
  }, [refreshTick]);

  const projKey = (p: ProjectPulse) => p.project_key || p.repo_path || p.project;

  const selectedProject: ProjectPulse | null =
    agora?.projects.find((p) => projKey(p) === selectedProjKey) ?? null;

  // Per-(projectKey:kind) owned-operation helpers (Codex M11-03 + M12-09)
  const opSlot = (projectKey: string, kind: string) => `${projectKey}::${kind}`;
  const beginDrawerOp = (kind: string, projectKey: string): number => {
    const id = ++nextOpIdRef.current;
    const slot = opSlot(projectKey, kind);
    setDrawerOps((cur) => ({ ...cur, [slot]: id }));
    return id;
  };
  const endDrawerOp = (kind: string, projectKey: string, id: number) => {
    const slot = opSlot(projectKey, kind);
    setDrawerOps((cur) => {
      if (cur[slot] !== id) return cur;
      const next = { ...cur };
      delete next[slot];
      return next;
    });
  };
  const isOpBusyForSelected = (kind: string) =>
    Boolean(selectedProjKey && drawerOps[opSlot(selectedProjKey, kind)] !== undefined);
  const guardBusyForSelected = isOpBusyForSelected('guard');

  function closeProjectDrawer() {
    wikiReqGenRef.current += 1;
    guardStatusGenRef.current += 1;
    guardScanGenRef.current += 1;
    activeProjKeyRef.current = null;
    setSelectedProjKey(null);
    setActiveBlocker(null);
    setLastSavedHandoff(null);
  }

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

  function openProjectDrawer(
    proj: ProjectPulse,
    initialTab: 'summary' | 'review' | 'wiki' | 'codemap' = 'summary',
    blocker: AgoraBlocker | null = null
  ) {
    const reqKey = projKey(proj);
    const wGen = ++wikiReqGenRef.current;
    guardScanGenRef.current += 1;
    activeProjKeyRef.current = reqKey;
    setSelectedProjKey(reqKey);
    setDrawerTab(initialTab);
    setActiveBlocker(blocker);
    setLiveReview(proj.latest_review);
    setCouncilResult(null);
    setCodeMap(null);
    setSymHits([]);
    setSymQuery('');
    setWikiPages([]);
    setActiveWikiPage('index.md');
    setGuardStatus(null);
    setGuardReport(null);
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
    if (!selectedProject?.repo_path || guardBusyForSelected || guardStatusState !== 'ready' || !guardStatus) return;
    const reqKey = projKey(selectedProject);
    const sGen = ++guardStatusGenRef.current;
    const opId = beginDrawerOp('guard', reqKey);
    try {
      const installing = !(guardStatus.installed && guardStatus.reachable);
      const res = installing
        ? await api.guardInstall(selectedProject.repo_path)
        : await api.guardUninstall(selectedProject.repo_path);
      if (guardStatusGenRef.current !== sGen || activeProjKeyRef.current !== reqKey) return;
      setGuardStatus(res.status);
      setGuardStatusState('ready');
      if (installing) {
        onToast(
          res.status.installed && res.status.reachable
            ? t('Pre-commit Guard ativado neste repositório.', 'Pre-commit Guard enabled for this repository.')
            : t(
                'Bloco gravado, mas o hook pré-commit não está alcançável — verifique comandos anteriores.',
                'Block written, but the pre-commit hook is unreachable — check earlier hook commands.'
              )
        );
      } else {
        onToast(
          t(
            'Pre-commit Guard removido (demais hooks preservados).',
            'Pre-commit Guard removed (other hooks preserved).'
          )
        );
      }
    } catch (err) {
      if (guardStatusGenRef.current !== sGen || activeProjKeyRef.current !== reqKey) return;
      setGuardStatusState('error');
      onToast(
        err instanceof Error
          ? err.message
          : t('Falha ao atualizar Pre-commit Guard.', 'Failed to update Pre-commit Guard.')
      );
    } finally {
      endDrawerOp('guard', reqKey, opId);
    }
  }

  async function handleQuickGuardScan() {
    if (!selectedProject?.repo_path || guardBusyForSelected) return;
    const reqKey = projKey(selectedProject);
    const scanGen = ++guardScanGenRef.current;
    const opId = beginDrawerOp('guard', reqKey);
    try {
      const rep = await api.guardScan(selectedProject.repo_path, false);
      if (guardScanGenRef.current !== scanGen || activeProjKeyRef.current !== reqKey) return;
      setGuardReport(rep);
      const cov = rep.coverage_complete
        ? t('cobertura completa', 'complete coverage')
        : t('cobertura parcial', 'partial coverage');
      onToast(
        rep.passed
          ? t(
              `Guard passou (${cov}): ${tn(rep.files_scanned, ['arquivo', 'arquivos'], ['file', 'files'])} sem bloqueadores.`,
              `Guard passed (${cov}): ${tn(rep.files_scanned, ['arquivo', 'arquivos'], ['file', 'files'])} scanned, 0 blockers.`
            )
          : t(
              `Guard bloqueou (${tn(rep.risks.length, ['risco', 'riscos'], ['issue', 'issues'])}): ${rep.risks[0] || ''}`,
              `Guard blocked (${tn(rep.risks.length, ['risco', 'riscos'], ['issue', 'issues'])}): ${rep.risks[0] || ''}`
            )
      );
    } catch (err) {
      if (guardScanGenRef.current !== scanGen || activeProjKeyRef.current !== reqKey) return;
      onToast(err instanceof Error ? err.message : t('Falha ao rodar scan do Guard.', 'Failed to run Guard scan.'));
    } finally {
      endDrawerOp('guard', reqKey, opId);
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
    const holderLabel = providerName(holder, locale);
    try {
      const res = await api.orchestratorLeaseAcquire({
        repo_path: b.repo_path,
        files: ['*'],
        holder_provider: holder,
        reason: `Equinox collision guard (${b.project})`,
        ttl_mins: 20,
      });
      invalidateCachedPrefix('agora');
      invalidateCachedPrefix('topology');
      if (res.conflicts && res.conflicts.length > 0) {
        const c = res.conflicts[0];
        onToast(
          t(
            `Arquivos de ${b.project} já estão reservados por ${providerName(c.held_by_provider, locale)}.`,
            `Files in ${b.project} are already locked by ${providerName(c.held_by_provider, locale)}.`
          )
        );
        onNavigate('flow');
        return;
      }
      if (!res.acquired || res.acquired.length === 0) {
        onToast(
          t(
            `Nenhuma trava adquirida para ${b.project} — verifique no Fluxo.`,
            `No file lock acquired for ${b.project} — inspect under Flow.`
          )
        );
        onNavigate('flow');
        return;
      }
      onToast(
        t(
          `Arquivos de ${b.project} reservados para ${holderLabel} por 20 min.`,
          `Files in ${b.project} locked for ${holderLabel} for 20 min.`
        )
      );
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Não foi possível reservar os arquivos.', 'Could not lock files.'));
      onNavigate('flow');
    }
  }

  async function copyWithFallback(text: string, title: string, successToast: string) {
    if (!navigator.clipboard?.writeText) {
      setCopyFallback({ title, text });
      return;
    }
    try {
      await navigator.clipboard.writeText(text);
      onToast(successToast);
    } catch {
      setCopyFallback({ title, text });
    }
  }

  // P1-10 + R2-P1-02: Fetch full untruncated resume_prompt via read-only GET /api/handoffs/{id}
  // (never truncates via Agora summary, never mutates ownership via handoffClaim!).
  async function handleCopyPendingHandoff(handoffId: string | null, directPrompt?: string | null) {
    let text = (directPrompt || '').trim();
    if (!text && handoffId) {
      try {
        const full = await api.handoffGet(handoffId);
        text = (full.resume_prompt || full.pending_next_steps || '').trim();
      } catch (err) {
        onToast(
          err instanceof Error
            ? err.message
            : t('Não foi possível carregar o prompt completo de retomada.', 'Could not load full resume prompt.')
        );
        return;
      }
    }
    if (!text) return;
    await copyWithFallback(
      text,
      t('Copiar prompt de retomada', 'Copy resume prompt'),
      t('Prompt de retomada copiado.', 'Resume prompt copied.')
    );
  }

  async function handleGenerateReview(engine: 'local' | 'codex' | 'claude') {
    if (!selectedProject?.repo_path) return;
    const reqKey = projKey(selectedProject);
    const opKind = `rev_${engine}`;
    const opId = beginDrawerOp(opKind, reqKey);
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
      onToast(
        t(
          `Revisão concluída via ${providerName(engine, 'pt')}.`,
          `Review finished via ${providerName(engine, 'en')}.`
        )
      );
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao revisar diff.', 'Could not run review.'));
    } finally {
      endDrawerOp(opKind, reqKey, opId);
    }
  }

  async function handleRunCouncil(proj: ProjectPulse, openDrawerAfter = true) {
    if (!proj.repo_path) {
      onToast(t('Este projeto não tem repositório Git local.', 'This project has no local Git repository.'));
      return;
    }
    const primaryAuthor = proj.sessions[0]?.provider?.toLowerCase();
    const key = projKey(proj);
    const opId = beginDrawerOp('rev_council', key);
    try {
      const res = await api.reviewCouncil({
        repo_path: proj.repo_path,
        project: proj.project,
        author_provider:
          primaryAuthor && ['claude', 'codex', 'gemini'].includes(primaryAuthor) ? primaryAuthor : undefined,
        notify_author: true,
      });
      // M12-09: Only update the drawer in place if the user still has THIS project open — NEVER auto-reopen
      // a closed drawer or hijack another project! Instead provide a clickable "View review" action on the toast.
      const isViewingThisProject = activeProjKeyRef.current === key;
      if (isViewingThisProject) {
        if (openDrawerAfter) setDrawerTab('review');
        setLiveReview(res.card);
        setCouncilResult(res);
      }
      const msg = res.deduplicated
        ? t(
            `Revisão recente reutilizada (${res.coverage_pct ?? 100}% coberto).`,
            `Reused recent review (${res.coverage_pct ?? 100}% covered).`
          )
        : res.consensus === 'unanimous_pass'
          ? t(
              `Duas IAs aprovaram ${proj.project} (${res.coverage_pct ?? 100}% do diff).`,
              `Two AIs approved ${proj.project} (${res.coverage_pct ?? 100}% of diff).`
            )
          : t(
              `Segunda opinião apontou riscos em ${proj.project}.`,
              `Second opinion flagged watchpoints in ${proj.project}.`
            );
      onToast(
        msg,
        !isViewingThisProject
          ? {
              label: t('Ver revisão', 'View review'),
              onClick: () => {
                openProjectDrawer(proj, 'review');
                setLiveReview(res.card);
                setCouncilResult(res);
              },
            }
          : undefined
      );
      onRefresh();
    } catch (err) {
      onToast(
        err instanceof Error ? err.message : t('Erro ao pedir segunda opinião.', 'Could not run second opinion.')
      );
    } finally {
      endDrawerOp('rev_council', key, opId);
    }
  }

  async function handleApproveReview(id: string) {
    try {
      const res = await api.reviewApprove(id);
      if (!res.ok) {
        onToast(t('Não foi possível confirmar a aprovação.', 'Could not confirm approval.'));
        return;
      }
      setLiveReview((cur) => (cur && cur.id === id ? { ...cur, approved: true } : cur));
      onToast(t('Revisão aprovada.', 'Review approved.'));
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao aprovar.', 'Approval failed.'));
    }
  }

  async function handleRequestFix(cardId: string) {
    if (!selectedProject) return;
    const reqKey = projKey(selectedProject);
    const rawAuthor = selectedProject.sessions[0]?.provider?.toLowerCase() || 'claude';
    const target = ['claude', 'codex', 'gemini', 'local'].includes(rawAuthor) ? rawAuthor : 'claude';
    const opId = beginDrawerOp('req_fix', reqKey);
    try {
      await api.reviewRequestFix(cardId, { to_provider: target });
      onToast(
        t(
          `Pedido de correção enviado para ${providerName(target, 'pt')}.`,
          `Fix request sent to ${providerName(target, 'en')}.`
        )
      );
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao enviar pedido.', 'Failed to send fix request.'));
    } finally {
      endDrawerOp('req_fix', reqKey, opId);
    }
  }

  async function handleCompileWiki() {
    if (!selectedProject?.repo_path) return;
    const reqKey = projKey(selectedProject);
    const repoPath = selectedProject.repo_path;
    const wGen = ++wikiReqGenRef.current;
    const opId = beginDrawerOp('wiki', reqKey);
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
      onToast(err instanceof Error ? err.message : t('Erro ao compilar notas.', 'Failed to compile notes.'));
    } finally {
      endDrawerOp('wiki', reqKey, opId);
    }
  }

  async function handleBuildCodeMap() {
    if (!selectedProject?.repo_path) return;
    const reqKey = projKey(selectedProject);
    const opId = beginDrawerOp('map', reqKey);
    try {
      const sum = await api.codemapBuild(selectedProject.repo_path);
      if (activeProjKeyRef.current !== reqKey) return;
      setCodeMap(sum);
      onToast(
        t(
          `Mapa indexado: ${tn(sum.symbols_indexed, ['símbolo', 'símbolos'], ['symbol', 'symbols'])} em ${sum.duration_ms}ms.`,
          `Code map indexed: ${tn(sum.symbols_indexed, ['símbolo', 'símbolos'], ['symbol', 'symbols'])} in ${sum.duration_ms}ms.`
        )
      );
    } catch (err) {
      if (activeProjKeyRef.current !== reqKey) return;
      onToast(err instanceof Error ? err.message : t('Erro ao mapear código.', 'Failed to build code map.'));
    } finally {
      endDrawerOp('map', reqKey, opId);
    }
  }

  async function handleSearchSymbol(e: React.FormEvent) {
    e.preventDefault();
    if (!selectedProject?.repo_path || !symQuery.trim()) return;
    const reqKey = projKey(selectedProject);
    const opId = beginDrawerOp('sym', reqKey);
    try {
      const r = await api.codemapSearch(selectedProject.repo_path, symQuery.trim());
      if (activeProjKeyRef.current === reqKey) setSymHits(r.symbols);
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao buscar símbolo.', 'Symbol search failed.'));
    } finally {
      endDrawerOp('sym', reqKey, opId);
    }
  }

  const askSeqRef = useRef(0);
  const askingRef = useRef(false);
  async function openAskModal() {
    setAskOpen(true);
    if (askingRef.current) return;
    const seq = ++askSeqRef.current;
    try {
      const r = await api.chatList();
      if (seq !== askSeqRef.current || askingRef.current) return;
      // R10/R11: Authoritative server replace so deleted messages stay deleted without racing sends.
      setChatMsgs(r.messages);
    } catch {
      // ignore
    }
  }

  const askModeExhausted = useMemo(() => {
    if (askMode !== 'claude' && askMode !== 'codex' && askMode !== 'gemini') return false;
    return isProviderQuotaExhausted(resolveProviderQuotaSnapshot(askMode, adaptive, topology));
  }, [askMode, adaptive, topology]);

  // P0-02: Auto-fallback Ask mode if currently selected provider hits >=98% during a live refresh!
  useEffect(() => {
    if (askModeExhausted) {
      setAskMode('auto');
    }
  }, [askModeExhausted]);

  async function handleAsk(e: React.FormEvent) {
    e.preventDefault();
    const submitted = askPrompt.trim();
    if (!submitted) return;
    if (askModeExhausted) {
      onToast(
        t(
          `${providerName(askMode, locale)} atingiu o limite semanal — escolha outra IA ou GPU local.`,
          `${providerName(askMode, locale)} reached its weekly limit — pick another AI or local GPU.`
        )
      );
      setAskMode('auto');
      return;
    }
    askSeqRef.current += 1;
    askingRef.current = true;
    setAsking(true);
    try {
      const res = await api.chatSend({ mode: askMode, prompt: submitted });
      setChatMsgs((prev) => {
        const ids = new Set(prev.map((m) => m.id));
        const next = [...prev];
        if (!ids.has(res.user_message.id)) next.push(res.user_message);
        if (!ids.has(res.assistant_message.id)) next.push(res.assistant_message);
        return next;
      });
      setAskPrompt((cur) => (cur.trim() === submitted ? '' : cur));
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao enviar pedido.', 'Could not send prompt.'));
    } finally {
      askingRef.current = false;
      setAsking(false);
    }
  }

  // Single weekly recommendation shared with Health > Limits
  const nextRec = useMemo(() => nextAi(topology, setup, agora, adaptive), [topology, setup, agora, adaptive]);

  // Ranked plain-language Needs stack + sync urgentCount to topbar Now dot
  const needs = useMemo(
    () => buildNeeds(agora, topology, nextRec, locale, adaptive, setup),
    [agora, topology, nextRec, locale, adaptive, setup]
  );

  useEffect(() => {
    window.dispatchEvent(
      new CustomEvent('equinox:needs-count', { detail: { urgentCount: needs.urgentCount } })
    );
  }, [needs.urgentCount]);

  function closeHandoffModal() {
    handoffModalGenRef.current += 1;
    hfPreviewSeqRef.current += 1;
    setHandoffOpen(false);
    setHfPreviewOpen(false);
    setHfServerPreview(null);
    setHfPreviewError(null);
    setHfPreviewLoading(false);
    setHfSessionId(undefined);
  }

  // R3-P1-01: Immediately clear cached server preview whenever target repo/session/route changes
  // so collapsing Preview on checkout A and switching to B NEVER shows A's branch or dirty count!
  useEffect(() => {
    hfPreviewSeqRef.current += 1;
    setHfServerPreview(null);
    setHfPreviewError(null);
  }, [hfRepo, hfProj, hfFrom, hfTo, hfSessionId]);

  // R2-P1-04 + R3-P2-02: Fetch exact backend-assembled dry-run handoff preview with uncapped
  // `dirty_files_count` and explicit error reporting (never silently substituting an approximate prompt).
  useEffect(() => {
    if (!handoffOpen || !hfPreviewOpen) return;
    const seq = ++hfPreviewSeqRef.current;
    const reqRepoKey = normalizeRepoKey(hfRepo);
    const reqSessionId = hfSessionId;
    setHfPreviewLoading(true);
    setHfPreviewError(null);
    const timer = window.setTimeout(() => {
      api
        .handoffPreview({
          live_session_id: reqSessionId,
          project: hfProj.trim() || undefined,
          repo_path: hfRepo.trim() || undefined,
          source_provider: hfFrom,
          target_provider: hfTo,
          title: hfProj.trim() ? `${t('Bastão', 'Handoff')}: ${hfProj.trim()}` : undefined,
          completed_summary: hfDone.trim() || undefined,
          pending_next_steps: hfNext.trim() || undefined,
        })
        .then((res) => {
          if (seq !== hfPreviewSeqRef.current) return;
          setHfServerPreview({
            repoKey: reqRepoKey,
            sessionId: reqSessionId,
            prompt: res.resume_prompt,
            branch: res.git_branch,
            dirtyCount: res.dirty_files_count ?? res.touched_files.length,
          });
          setHfPreviewError(null);
        })
        .catch((err) => {
          if (seq !== hfPreviewSeqRef.current) return;
          setHfServerPreview(null);
          setHfPreviewError(
            err instanceof Error
              ? err.message
              : t('Não foi possível gerar a prévia exata agora.', 'Could not generate exact prompt preview right now.')
          );
        })
        .finally(() => {
          if (seq === hfPreviewSeqRef.current) setHfPreviewLoading(false);
        });
    }, 150);
    return () => window.clearTimeout(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [handoffOpen, hfPreviewOpen, hfSessionId, hfProj, hfRepo, hfFrom, hfTo, hfDone, hfNext]);

  // Cycle 3 + P2-05: Wait until Agora has loaded before consuming cold-start Ctrl+K handoff request
  // so active projectScope pre-fills the composer reliably instead of opening empty.
  useEffect(() => {
    if (!requestedHandoffOpen || !agora) return;
    const scopedProj = projectScope
      ? (agora.projects ?? []).find((p) =>
          matchesProjectScope({ projectKey: p.project_key, project: p.project, repoPath: p.repo_path }, projectScope)
        )
      : (agora.projects ?? [])[0];
    openHandoffForm(scopedProj);
    onClearRequestedHandoff?.();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [requestedHandoffOpen, agora]);

  const connectedProviders: Array<'claude' | 'codex' | 'gemini'> = useMemo(() => {
    const out: Array<'claude' | 'codex' | 'gemini'> = [];
    if (setup.claude_connected) out.push('claude');
    if (setup.codex_connected) out.push('codex');
    if (setup.gemini_connected) out.push('gemini');
    return out;
  }, [setup.claude_connected, setup.codex_connected, setup.gemini_connected]);

  function pickConnectedTarget(src: 'claude' | 'codex' | 'gemini'): 'claude' | 'codex' | 'gemini' | 'any' {
    return pickBestAvailableProvider(src, setup, topology, adaptive, nextRec.unavailable ? null : nextRec.provider)
      .provider;
  }

  function localizeSessionReason(raw: string | undefined): string {
    if (!raw || locale !== 'en') return raw || '';
    return raw
      .replace(/^Ativo agora$/i, 'Active now')
      .replace(/^Aguardando você$/i, 'Waiting on you')
      .replace(/^Aguardando resposta$/i, 'Waiting for your answer')
      .replace(/^Em pausa$/i, 'Idle')
      .replace(/^Livre$/i, 'Idle')
      .replace(/^Passagem de bastão:/i, 'Handoff:')
      .replace(/^Última atividade há\s*/i, 'Last active ')
      .replace(/^Sessão longa$/i, 'Long session');
  }

  function localizeProjectHeadline(p: ProjectPulse): string {
    if (locale !== 'en') return p.headline_pt;
    const raw = (p.headline_en || p.headline_pt || '').trim();
    return raw
      .replace(/^Passagem de bastão:\s*/i, 'Handoff: ')
      .replace(/^Sessões gerais\b/i, 'General sessions')
      .replace(/\bAtivo agora\b/gi, 'Active now')
      .replace(/\bÚltima atividade há\s*/gi, 'Last active ')
      .replace(/\bSem sessão ativa\b/gi, 'No active session');
  }

  // Critic §2.3: Open form prefilled with focus on REQUIRED Next step (never silently invent default text!)
  function openHandoffForm(
    p?: ProjectPulse,
    fromOverride?: 'claude' | 'codex' | 'gemini',
    toOverride?: 'claude' | 'codex' | 'gemini' | 'any',
    sessionIdOverride?: string
  ) {
    handoffModalGenRef.current += 1;
    setHfServerPreview(null);
    setHfPreviewError(null);
    setHfDone('');
    setHfNext('');
    const isEligibleTarget = (prov: 'claude' | 'codex' | 'gemini') =>
      connectedProviders.includes(prov) &&
      !isProviderQuotaExhausted(resolveProviderQuotaSnapshot(prov, adaptive, topology));
    if (p) {
      setHfProj(p.project);
      setHfRepo(p.repo_path || '');
      const exactSession = sessionIdOverride ? p.sessions.find((s) => s.id === sessionIdOverride) : undefined;
      // P1-07: When fromOverride is supplied without an explicit sessionId, restrict to that provider's sessions
      // so a Claude -> Codex handoff NEVER attaches Codex's session ID!
      const candidateSessions = fromOverride
        ? p.sessions.filter((s) => normalizeProviderId(s.provider) === fromOverride)
        : p.sessions;
      const heaviest =
        exactSession ??
        candidateSessions.reduce<typeof candidateSessions[number] | undefined>(
          (best, cur) => (!best || cur.billable_tokens > best.billable_tokens ? cur : best),
          candidateSessions[0]
        );
      setHfSessionId(heaviest?.id);
      const src =
        fromOverride ??
        (heaviest?.provider ? (normalizeProviderId(heaviest.provider) as 'claude' | 'codex' | 'gemini') : 'claude');
      const safeSrc = src === ('local' as string) ? 'claude' : src;
      setHfFrom(safeSrc);
      const target =
        toOverride && (toOverride === 'any' || isEligibleTarget(toOverride))
          ? toOverride
          : pickConnectedTarget(safeSrc);
      setHfTo(target);
    } else {
      setHfProj('');
      setHfRepo('');
      setHfSessionId(undefined);
      const safeSrc = fromOverride ?? connectedProviders[0] ?? 'claude';
      setHfFrom(safeSrc);
      const target =
        toOverride && (toOverride === 'any' || isEligibleTarget(toOverride))
          ? toOverride
          : pickConnectedTarget(safeSrc);
      setHfTo(target);
    }
    setHandoffOpen(true);
  }

  async function handleSaveHandoff(e: React.FormEvent) {
    e.preventDefault();
    if (!hfProj.trim() || !hfRepo.trim() || !hfNext.trim()) return;
    if (
      hfTo !== 'any' &&
      isProviderQuotaExhausted(resolveProviderQuotaSnapshot(hfTo, adaptive, topology))
    ) {
      onToast(
        t(
          `${providerName(hfTo, locale)} atingiu o limite semanal — escolha outra IA de destino.`,
          `${providerName(hfTo, locale)} is at its weekly limit — choose another target AI.`
        )
      );
      return;
    }
    setSavingHf(true);
    const captureModalGen = handoffModalGenRef.current;
    const captureProjKey = activeProjKeyRef.current;
    const captureRepoKey = normalizeRepoKey(hfRepo);
    try {
      const cleanProj = hfProj.trim();
      const cleanRepo = hfRepo.trim();
      const cleanDone = hfDone.trim();
      const cleanNext = hfNext.trim();
      // P1-08 + R2-P1-04: Send exact `completed_summary` and `pending_next_steps` without duplicating
      // next-step into `objective`, matching `POST /api/handoffs/preview` byte-for-byte!
      const saved = await api.handoffCapture({
        live_session_id: hfSessionId,
        project: cleanProj,
        repo_path: cleanRepo,
        source_provider: hfFrom,
        target_provider: hfTo,
        title: `${t('Bastão', 'Handoff')}: ${cleanProj}`,
        completed_summary: cleanDone || undefined,
        pending_next_steps: cleanNext,
      });
      const finalPrompt = saved?.resume_prompt || '';
      const targetLabel = hfTo === 'any' ? t('qualquer IA conectada', 'any connected AI') : providerName(hfTo, locale);
      // P1-09 + R2-P1-05 + R3-P1-02: Only populate inline drawer Copy banner if the SAME drawer
      // is STILL open right now (read live `activeProjKeyRef.current`, NEVER stale closure!),
      // and only close/reset modal if the user hasn't already closed or reopened a newer composer!
      if (
        captureProjKey &&
        activeProjKeyRef.current === captureProjKey &&
        (!selectedProject?.repo_path || normalizeRepoKey(selectedProject.repo_path) === captureRepoKey)
      ) {
        setLastSavedHandoff({
          projectKey: captureProjKey,
          target: targetLabel,
          prompt: finalPrompt,
        });
      }
      if (handoffModalGenRef.current === captureModalGen) {
        setHandoffOpen(false);
        setHfPreviewOpen(false);
        setHfServerPreview(null);
        setHfPreviewError(null);
        setHfSessionId(undefined);
        setHfDone('');
        setHfNext('');
      }
      onToast(
        t(
          `Bastão salvo para ${hfTo === 'any' ? 'qualquer IA conectada' : providerName(hfTo, 'pt')}.`,
          `Handoff saved for ${hfTo === 'any' ? 'any connected AI' : providerName(hfTo, 'en')}.`
        ),
        finalPrompt
          ? {
              label: t('Copiar prompt', 'Copy prompt'),
              onClick: () => {
                void copyWithFallback(
                  finalPrompt,
                  t('Copiar prompt de retomada', 'Copy resume prompt'),
                  t('Prompt de retomada copiado.', 'Resume prompt copied.')
                );
              },
            }
          : undefined
      );
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao salvar bastão.', 'Could not save handoff.'));
    } finally {
      setSavingHf(false);
    }
  }

  // P1-07 + R2-P1-03 + R3-P1-01: Only read `hfServerPreview` when its `repoKey` & `sessionId`
  // match the CURRENT form inputs so switching checkout A -> B never leaks A's branch or dirty count!
  function resolveVerifiedHandoffContext() {
    const repoKey = normalizeRepoKey(hfRepo);
    const projects = agora?.projects ?? [];
    const matchedProj = repoKey
      ? projects.find((p) => normalizeRepoKey(p.repo_path) === repoKey)
      : (() => {
          const want = hfProj.trim().toLowerCase();
          if (!want) return undefined;
          const byName = projects.filter((p) => p.project.trim().toLowerCase() === want);
          return byName.length === 1 ? byName[0] : undefined;
        })();

    const topoSessions = (topology?.providers ?? []).flatMap((pn) =>
      (pn.sessions ?? []).map((s) => ({ ...s, providerId: normalizeProviderId(pn.provider) }))
    );
    const repoMatches = (sRepo: string | null | undefined) =>
      !repoKey || normalizeRepoKey(sRepo) === repoKey;
    const linkedTopo = hfSessionId
      ? topoSessions.find((s) => s.id === hfSessionId && repoMatches(s.repo_path))
      : repoKey
        ? topoSessions.find((s) => normalizeRepoKey(s.repo_path) === repoKey && s.providerId === hfFrom)
        : undefined;
    const linkedAgora = hfSessionId
      ? matchedProj?.sessions.find((s) => s.id === hfSessionId && repoMatches(s.repo_path))
      : matchedProj?.sessions.find((s) => normalizeProviderId(s.provider) === hfFrom);

    const previewMatches =
      hfServerPreview &&
      hfServerPreview.repoKey === repoKey &&
      hfServerPreview.sessionId === hfSessionId;
    const branch = (previewMatches ? hfServerPreview.branch : null) || linkedTopo?.git_branch?.trim() || undefined;
    const dirtyCount =
      (previewMatches ? hfServerPreview.dirtyCount : undefined) ??
      linkedTopo?.dirty_files_count ??
      linkedAgora?.dirty_files_count ??
      0;
    return { matchedProj, linkedTopo, branch, dirtyCount };
  }

  async function handleOpportunityAction(opp: SavingsOpportunity) {
    if (opp.action_kind === 'terse') {
      const prevMode = (setup.terse_mode ?? 'off') as 'off' | 'direct' | 'ultra';
      try {
        await api.setupTerseMode('direct');
        onRefresh();
        onToast(
          t(
            'Respostas diretas ativadas em CLAUDE.md, AGENTS.md e GEMINI.md.',
            'Shorter replies enabled in CLAUDE.md, AGENTS.md, and GEMINI.md.'
          ),
          {
            label: t('Desfazer', 'Undo'),
            onClick: async () => {
              await api.setupTerseMode(prevMode === 'direct' ? 'off' : prevMode);
              onRefresh();
              onToast(t('Estilo de resposta restaurado.', 'Reply style restored.'));
            },
          }
        );
      } catch (err) {
        onToast(err instanceof Error ? err.message : t('Não foi possível ativar.', 'Could not enable.'));
      }
      return;
    }
    if (opp.action_kind === 'gateway') {
      setSavingsDrawerOpen(false);
      onNavigate('health');
      onOpenHealthDrawer('gateway');
      return;
    }
    if (opp.action_kind === 'plan') {
      setSavingsDrawerOpen(false);
      onNavigate('health');
      onOpenHealthDrawer('adaptive');
      return;
    }
    if (opp.action_kind === 'local') {
      setSavingsDrawerOpen(false);
      onOpenSettings('local');
      return;
    }
    setSavingsDrawerOpen(false);
    onNavigate('health');
    onOpenHealthDrawer('economics');
  }

  function opportunityButtonLabel(kind: string): string {
    if (kind === 'terse') return t('Ativar', 'Turn on');
    if (kind === 'gateway') return t('Revisar e ativar', 'Review and turn on');
    if (kind === 'plan') return t('Ver o plano', 'See the plan');
    if (kind === 'local') return t('Configurar', 'Set up');
    return t('Ver detalhes', 'See details');
  }

  function handleNeedAction(card: NeedCard) {
    setMoreNeedsOpen(false);
    if (card.actionKind === 'coordinate') {
      const repoPath = card.blocker?.repo_path || card.project?.repo_path || '';
      const firstProv = card.project?.provider_lanes?.find(
        (l) => l.provider !== 'local' && l.state !== 'none' && l.session_count > 0
      )?.provider;
      if (repoPath && onCoordinateCollision) {
        onCoordinateCollision({
          repoPath,
          project: card.kicker,
          provider: firstProv,
          filesPreview: card.filesPreview ?? [],
          gitStatusUnavailable: card.gitStatusUnavailable,
          coordinationRecorded: card.coordinationRecorded,
        });
      } else {
        onNavigate('flow');
      }
      return;
    }
    if (card.actionKind === 'protect' && card.blocker) {
      handleProtectCollision(card.blocker);
      return;
    }
    if (card.actionKind === 'handoff') {
      openHandoffForm(card.project, card.sourceProvider, card.targetProvider, card.sourceSessionId);
      return;
    }
    if (card.project) {
      openProjectDrawer(
        card.project,
        card.actionKind === 'review' ? 'review' : 'summary',
        card.actionKind === 'summary' ? (card.blocker ?? null) : null
      );
    }
  }

  const localReady = setup.local_ready || overview.engine.status === 'ready';
  const connectedCount = [setup.claude_connected, setup.codex_connected, setup.gemini_connected].filter(Boolean).length;
  const hooksAndRulesReady = Boolean(setup.hooks_installed && setup.protocols_synced);
  const coderModelReady = localReady && (Boolean(setup.coder_ready) || !setup.magnitude_online);
  const showQuickstart = !quickstartDismissed && (connectedCount === 0 || !localReady || !hooksAndRulesReady);

  async function handleQuickstartEnableHooks() {
    if (qsActivatingHooks) return;
    setQsActivatingHooks(true);
    try {
      await api.setupHooks(true);
      await api.setupProtocols(true);
      onToast(
        t(
          'Hooks e regras do Equinox ativados em todas as IAs!',
          'Equinox hooks and rules enabled across all AIs!'
        )
      );
      onRefresh();
    } catch (err) {
      onToast(
        err instanceof Error
          ? err.message
          : t('Falha ao ativar hooks/regras.', 'Failed to enable hooks/rules.')
      );
    } finally {
      setQsActivatingHooks(false);
    }
  }

  // Reconciled Savings (exact cent agreement between card, drawer, Costs, and Limits — M12-03 + M12-04 + M13-05 + M13-06!)
  const currency = econ?.currency ?? 'USD';
  const usdToBrl = econ?.usd_to_brl ?? 5.5;
  const savings = useMemo(() => savedUsd(econ, adaptive, 30, currency, usdToBrl), [econ, adaptive, currency, usdToBrl]);
  const topOpportunity = econ?.opportunities?.[0] ?? null;
  const potentialMoreUsd = econ?.potential_monthly_savings_usd ?? topOpportunity?.est_monthly_usd ?? 0;

  // Projects list (56px rows; honors global topbar ProjectScope + never buckets active projects as quiet!)
  const allProjects = agora?.projects ?? [];
  const scopedProjects = projectScope
    ? allProjects.filter((p) =>
        matchesProjectScope({ projectKey: p.project_key, project: p.project, repoPath: p.repo_path }, projectScope)
      )
    : allProjects;
  const isProjectActive = (p: ProjectPulse) =>
    p.state !== 'calm' ||
    (p.provider_lanes ?? []).some(
      (l) => l.state === 'working' || l.state === 'attention' || l.state === 'review'
    ) ||
    p.sessions.some((s) => s.state === 'working' || s.state === 'needs_attention');
  const queryNorm = projFilter.trim().toLowerCase();
  const filteredProjects = queryNorm
    ? scopedProjects.filter(
        (p) =>
          p.project.toLowerCase().includes(queryNorm) ||
          p.headline_pt.toLowerCase().includes(queryNorm) ||
          (p.headline_en || '').toLowerCase().includes(queryNorm) ||
          p.providers.some((pr) => pr.toLowerCase().includes(queryNorm))
      )
    : scopedProjects;
  const activeProjects = filteredProjects.filter(isProjectActive);
  const idleProjects = filteredProjects.filter((p) => !isProjectActive(p));
  const visibleProjects =
    projectScope || queryNorm || showIdleProjects || activeProjects.length === 0 ? filteredProjects : activeProjects;

  // Scope urgent & suggestion cards cleanly when global ProjectScope is active (preserving global non-project alerts!)
  const scopedNeeds = useMemo(() => {
    if (!projectScope) return needs;
    const keepCard = (c: NeedCard) => {
      if (!c.projectKey && !c.project) return true;
      return matchesProjectScope(
        {
          projectKey: c.projectKey ?? c.project?.project_key ?? null,
          project: c.project?.project ?? null,
          repoPath: c.project?.repo_path ?? null,
        },
        projectScope
      );
    };
    const urgent = needs.urgent.filter(keepCard);
    const suggestions = needs.suggestions.filter(keepCard);
    const top = urgent.slice(0, 2);
    const all = [...urgent, ...suggestions];
    return {
      ...needs,
      urgent,
      urgentCount: urgent.length,
      suggestions,
      top,
      all,
      overflowCount: Math.max(0, urgent.length - top.length) + suggestions.length,
    };
  }, [needs, projectScope]);

  const activeWorkingProjects = scopedProjects.filter(
    (p) => p.state === 'working' || (p.provider_lanes ?? []).some((l) => l.state === 'working')
  ).length;
  const workingAiCount = (topology?.providers ?? []).filter((p) => p.active_count > 0).length;

  // Calm Hero Headline (Blueprint §3.1)
  const heroTitle = !agora
    ? t('Sincronizando suas IAs…', 'Syncing your AIs…')
    : scopedNeeds.urgentCount === 1
      ? t('1 coisa precisa de você', '1 thing needs you')
      : scopedNeeds.urgentCount > 1
        ? t(`${scopedNeeds.urgentCount} coisas precisam de você`, `${scopedNeeds.urgentCount} things need you`)
        : activeWorkingProjects > 0
          ? t(
              `Tudo certo. ${tn(Math.max(1, workingAiCount), ['IA trabalhando', 'IAs trabalhando'], ['AI working', 'AIs working'])} em ${tn(activeWorkingProjects, ['projeto', 'projetos'], ['project', 'projects'])}.`,
              `All good. ${tn(Math.max(1, workingAiCount), ['IA trabalhando', 'IAs trabalhando'], ['AI working', 'AIs working'])} on ${tn(activeWorkingProjects, ['projeto', 'projetos'], ['project', 'projects'])}.`
            )
          : t('Tudo calmo.', 'All quiet.');

  const heroSub = t(nextRec.headlinePt, nextRec.headlineEn);

  const urgentProjectKeys = useMemo(
    () => new Set(needs.all.filter((c) => c.urgent && c.projectKey).map((c) => c.projectKey!)),
    [needs.all]
  );

  // Header provider metadata with 12px phase discs
  const headerProviders = useMemo(() => {
    const topoMap = new Map((topology?.providers ?? []).map((p) => [p.provider, p]));
    return [
      { id: 'claude' as const, name: 'Claude', connected: setup.claude_connected, node: topoMap.get('claude') },
      { id: 'codex' as const, name: 'Codex', connected: setup.codex_connected, node: topoMap.get('codex') },
      { id: 'gemini' as const, name: 'Antigravity', connected: setup.gemini_connected, node: topoMap.get('gemini') },
    ];
  }, [topology, setup]);

  function findLane(p: ProjectPulse, prov: 'claude' | 'codex' | 'gemini' | 'local'): ProviderLanePulse | undefined {
    const hit = p.provider_lanes?.find((l) => l.provider === prov);
    if (hit) return hit;
    if (prov === 'local' && p.recent_deliveries.length > 0) {
      return {
        provider: 'local',
        label: 'Local GPU',
        state: 'idle',
        session_count: p.recent_deliveries.length,
        status_pt: `${p.recent_deliveries.length}`,
        detail_pt: '',
      };
    }
    return undefined;
  }

  return (
    <div>
      {/* 1. CALM HERO — One sentence, one weekly recommendation, one button */}
      <div className="st-page-head">
        <div>
          <h1 className="st-h1">{heroTitle}</h1>
          <p className="st-sub">{heroSub}</p>
        </div>
        <button className="eq-btn primary sm" onClick={openAskModal}>
          <MessageSquare size={12} aria-hidden="true" /> {t('Perguntar às IAs', 'Ask your AIs')}
        </button>
      </div>

      {/* First-run 60s quickstart (shown ONLY when 0 AIs connected or GPU inactive) */}
      {showQuickstart && (
        <section className="eq-quickstart" aria-label={t('Configuração rápida', 'Quick setup')}>
          <div className="eq-quickstart-head">
            <div>
              <strong>{t('Configure o Equinox em 60 segundos', 'Set up Equinox in 60 seconds')}</strong>
              <span style={{ fontSize: 12, color: 'var(--eq-ink-2)', marginLeft: 8 }}>
                {t('Backup automático .equinox.orig.bak antes de qualquer mudança', 'Automatic .equinox.orig.bak backup before any change')}
              </span>
            </div>
            <button
              className="eq-btn ghost sm"
              onClick={() => {
                setQuickstartDismissed(true);
                try {
                  localStorage.setItem('equinox_quickstart_dismissed', '1');
                } catch {}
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
                <div style={{ fontSize: 12, color: 'var(--eq-ink-2)' }}>Claude, Codex, Antigravity</div>
              </div>
              <button className="eq-btn soft sm" onClick={() => onOpenSettings('connections')}>
                {connectedCount > 0 ? t('Gerenciar', 'Manage') : t('Conectar', 'Connect')}
              </button>
            </div>
            <div className={`eq-qs-step ${hooksAndRulesReady ? 'done' : ''}`}>
              <span className="eq-qs-num">{hooksAndRulesReady ? '✓' : '2'}</span>
              <div style={{ minWidth: 0 }}>
                <div style={{ fontWeight: 600, fontSize: 13 }}>
                  {t('Auto-offload, Hooks e Regras', 'Auto-offload, Hooks & Rules')}
                </div>
                <div style={{ fontSize: 12, color: 'var(--eq-ink-2)' }}>
                  {t(
                    'Redireciona edições ≥25L, filtra saídas longas e ativa uso da GPU ociosa',
                    'Redirects ≥25L edits, trims long CLI output & enables idle GPU usage'
                  )}
                </div>
              </div>
              <button
                className="eq-btn soft sm"
                disabled={qsActivatingHooks || hooksAndRulesReady}
                onClick={handleQuickstartEnableHooks}
              >
                {hooksAndRulesReady
                  ? t('Ativo', 'Active')
                  : qsActivatingHooks
                    ? t('Ativando…', 'Enabling…')
                    : t('Ativar agora', 'Enable now')}
              </button>
            </div>
            <div className={`eq-qs-step ${coderModelReady ? 'done' : ''}`}>
              <span className="eq-qs-num">{coderModelReady ? '✓' : '3'}</span>
              <div style={{ minWidth: 0 }}>
                <div style={{ fontWeight: 600, fontSize: 13 }}>{t('GPU local e modelo', 'Local GPU & model')}</div>
                <div style={{ fontSize: 12, color: 'var(--eq-ink-2)' }}>
                  {coderModelReady
                    ? overview.engine.active_model
                    : t('Baixe o modelo ideal para seu hardware a $0', 'Download the best model for your hardware at $0')}
                </div>
              </div>
              <button className="eq-btn soft sm" onClick={() => onOpenSettings('local')}>
                {coderModelReady ? t('Ativa', 'Ready') : t('Baixar modelo recomendado', 'Set up local model')}
              </button>
            </div>
          </div>
        </section>
      )}

      {/* 2. URGENT NEEDS STACK — Strictly matches hero urgentCount + quiet suggestions disclosure */}
      {(scopedNeeds.top.length > 0 || scopedNeeds.suggestions.length > 0) && (
        <section aria-label={t('O que precisa de você', 'What needs you')} style={{ marginBottom: 14 }}>
          {scopedNeeds.top.length > 0 && (
            <div className="eq-need-stack">
              {scopedNeeds.top.map((card) => (
                <div
                  key={card.id}
                  className={`eq-need ${card.tone === 'need' ? 'is-need' : card.tone === 'fail' ? 'is-fail' : ''}`}
                  onMouseEnter={() => setHoveredNeedProjKey(card.projectKey)}
                  onMouseLeave={() => setHoveredNeedProjKey(null)}
                >
                  <div className="eq-need-kicker">
                    <span
                      className={`eq-dot ${card.tone === 'fail' ? 'red' : card.tone === 'need' ? 'amber' : 'gray'}`}
                      aria-hidden="true"
                    />
                    <span>{card.kicker}</span>
                  </div>
                  <div className="eq-need-title">{card.title}</div>
                  <div className="eq-need-actions">
                    <button
                      type="button"
                      className={`eq-btn sm ${card.urgent ? 'primary' : 'soft'}`}
                      onClick={() => handleNeedAction(card)}
                    >
                      {card.actionLabel}
                    </button>
                  </div>
                </div>
              ))}
            </div>
          )}
          {scopedNeeds.overflowCount > 0 && (
            <div className="eq-need-more-row">
              <button
                type="button"
                className="eq-btn ghost sm"
                onClick={() => setMoreNeedsOpen(true)}
              >
                {scopedNeeds.top.length === 0
                  ? tn(
                      scopedNeeds.suggestions.length,
                      ['sugestão opcional', 'sugestões opcionais'],
                      ['optional suggestion', 'optional suggestions']
                    )
                  : scopedNeeds.urgent.length > scopedNeeds.top.length
                    ? t(
                        `Ver mais ${scopedNeeds.overflowCount} (avisos e sugestões)`,
                        `View ${scopedNeeds.overflowCount} more items & suggestions`
                      )
                    : tn(
                        scopedNeeds.suggestions.length,
                        ['sugestão opcional', 'sugestões opcionais'],
                        ['optional suggestion', 'optional suggestions']
                      )}
                <ArrowRight size={12} aria-hidden="true" />
              </button>
            </div>
          )}
        </section>
      )}

      {/* 3. CALM 56PX PARALLEL BOARD — Dominant center of Now (Projects × 4 AIs + dedicated trailing actions column) */}
      <section className="st-section" aria-label={t('Projetos e IAs', 'Projects and AIs')}>
        {allProjects.length >= 4 && (
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 10, marginBottom: 8 }}>
            <span className="st-section-label">
              {t('Projetos em andamento', 'Projects')}
            </span>
            <input
              type="search"
              className="eq-input"
              style={{ width: 210, padding: '5px 10px', fontSize: 12.5, height: 30 }}
              placeholder={t('Filtrar projetos…', 'Filter projects…')}
              value={projFilter}
              onChange={(e) => setProjFilter(e.target.value)}
              aria-label={t('Filtrar projetos', 'Filter projects')}
            />
          </div>
        )}

        {visibleProjects.length === 0 ? (
          <div className="st-panel-pad" style={{ textAlign: 'center', padding: '36px 20px' }}>
            <div style={{ fontSize: 15, fontWeight: 600 }}>
              {queryNorm
                ? t('Nenhum projeto encontrado.', 'No matching projects.')
                : t('Nenhum projeto ativo agora.', 'No active projects right now.')}
            </div>
            <div style={{ fontSize: 13, color: 'var(--eq-ink-3)', marginTop: 4 }}>
              {queryNorm
                ? t('Limpe a busca para ver todos os projetos.', 'Clear the search to view all projects.')
                : t(
                    'Assim que Claude, Codex ou Antigravity trabalharem em uma pasta, ela aparece aqui.',
                    'As soon as Claude, Codex, or Antigravity work in a folder, it appears here.'
                  )}
            </div>
            {queryNorm ? (
              <button className="eq-btn soft sm" style={{ marginTop: 14 }} onClick={() => setProjFilter('')}>
                {t('Mostrar todos', 'Show all')}
              </button>
            ) : projectScope && onClearProjectScope ? (
              <button className="eq-btn soft sm" style={{ marginTop: 14 }} onClick={onClearProjectScope}>
                {t('Ver todos os projetos', 'Show all projects')}
              </button>
            ) : (
              <button
                className="eq-btn primary sm"
                style={{ marginTop: 14 }}
                onClick={() => onOpenSettings('connections')}
              >
                {t('Conectar suas IAs', 'Connect your AIs')}
              </button>
            )}
          </div>
        ) : (
          <div className="eq-matrix is-calm">
            <div className="eq-matrix-head">
              <span>{t('Projeto', 'Project')}</span>
              {headerProviders.map((hp) => {
                // M15-09 + M16-05 + C16-CL-M01 + M17-03: Single canonical quota/provenance resolver!
                const snap = resolveProviderQuotaSnapshot(hp.id, adaptive, topology);
                const pct = snap.usedPct;
                const reset = snap.resetCountdown || snap.resetDayPt;
                const isEstimated = snap.isEstimate;
                const srcWord = locale === 'en' ? snap.sourceWordEn : snap.sourceWordPt;
                const tip = !hp.connected
                  ? t(`${hp.name} desconectado — clique para conectar`, `${hp.name} not connected — click to connect`)
                  : pct != null
                    ? t(
                        `${hp.name}: ${pct}% desta semana usado (${srcWord})${reset ? `, renova em ${reset}` : ''}`,
                        `${hp.name}: ${pct}% of this week used (${srcWord})${reset ? `, resets in ${reset}` : ''}`
                      )
                    : `${hp.name}`;
                return (
                  <button
                    key={hp.id}
                    type="button"
                    className={`eq-prov-head ${!hp.connected ? 'is-off' : ''}`}
                    title={tip}
                    aria-label={tip}
                    onClick={() => {
                      if (!hp.connected) onOpenSettings('connections');
                      else {
                        onNavigate('health');
                        onOpenHealthDrawer('adaptive');
                      }
                    }}
                  >
                    <span>{hp.name}</span>
                    {hp.connected ? (
                      <>
                        <PhaseDisc pct={pct} connected={true} estimated={isEstimated} />
                        {pct != null && (
                          <span
                            className="mono"
                            style={{
                              fontSize: 11,
                              color:
                                !isEstimated && pct >= QUOTA_EXHAUSTED_PCT
                                  ? 'var(--eq-fail)'
                                  : !isEstimated && pct >= 80
                                    ? 'var(--eq-need)'
                                    : 'var(--eq-ink-3)',
                            }}
                          >
                            {isEstimated ? `~${pct}%` : `${pct}%`}
                          </span>
                        )}
                      </>
                    ) : (
                      <span style={{ fontSize: 11, color: 'var(--eq-blue)' }}>{t('Conectar', 'Connect')}</span>
                    )}
                  </button>
                );
              })}
              <button
                type="button"
                className={`eq-prov-head ${!localReady ? 'is-off' : ''}`}
                title={
                  localReady
                    ? t(`GPU local pronta (${overview.engine.active_model})`, `Local GPU ready (${overview.engine.active_model})`)
                    : t('Configurar GPU local', 'Set up local GPU')
                }
                onClick={() => onOpenSettings('local')}
              >
                <span>{t('GPU local', 'Local GPU')}</span>
                <span className={`eq-dot ${localReady ? 'green' : 'gray'}`} aria-hidden="true" />
              </button>
              <span className="eq-matrix-head-actions" aria-hidden="true" />
            </div>

            {visibleProjects.map((p) => {
              const key = projKey(p);
              const isBusyCouncil = drawerOps[opSlot(key, 'rev_council')] !== undefined;
              const hasUrgent = urgentProjectKeys.has(key);
              const isLinked = hoveredNeedProjKey === key;
              const projName = p.project === 'Sessões gerais' ? t('Sessões gerais', 'General sessions') : p.project;
              const localizeTitle = (raw: string | undefined) => {
                if (!raw || locale !== 'en') return raw || '';
                return raw
                  .replace(/^Automação Codex \(/, 'Codex automation (')
                  .replace(/^Automação Claude \(/, 'Claude automation (')
                  .replace(/^Automação Antigravity \(/, 'Antigravity automation (')
                  .replace(/^Sessão Codex \(/, 'Codex session (')
                  .replace(/^Sessão Claude \(/, 'Claude session (')
                  .replace(/^Sessão Antigravity \(/, 'Antigravity session (');
              };
              const subLine = hasUrgent
                ? localizeTitle(p.sessions[0]?.title) || t(p.status_pt, `${tn(p.sessions.length, ['sessão', 'sessões'], ['session', 'sessions'])}`)
                : localizeProjectHeadline(p);
              const targetNext = (() => {
                const rawSrc = normalizeProviderId(p.sessions[0]?.provider);
                const src = rawSrc === 'local' ? 'claude' : rawSrc;
                return pickConnectedTarget(src);
              })();

              return (
                <div
                  key={key}
                  className={`eq-matrix-row ${hasUrgent ? 'is-attention' : ''} ${isLinked ? 'is-linked' : ''}`}
                  onClick={() => openProjectDrawer(p, 'summary')}
                >
                  <button
                    type="button"
                    className="eq-matrix-proj eq-matrix-proj-btn"
                    title={p.repo_path || projName}
                    onClick={(e) => {
                      e.stopPropagation();
                      openProjectDrawer(p, 'summary');
                    }}
                  >
                    <div className="eq-matrix-proj-name" style={{ display: 'flex', alignItems: 'center', gap: 6, minWidth: 0 }}>
                      <span style={{ minWidth: 0, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>{projName}</span>
                      {p.coordinated_by_equinox && !p.has_collision && (
                        <span
                          className="eq-pill green"
                          style={{ fontSize: 10, padding: '1px 6px', fontWeight: 500 }}
                          title={t(
                            'Coordenado pelo Equinox via travas de arquivo, missão ou recados entre IAs.',
                            'Coordinated by Equinox via file leases, mission, or cross-AI messages.'
                          )}
                        >
                          {t('Coordenado', 'Coordinated')}
                        </span>
                      )}
                    </div>
                    <div className="eq-matrix-proj-sub" title={subLine}>
                      {subLine}
                    </div>
                  </button>

                  {(['claude', 'codex', 'gemini', 'local'] as const).map((prov) => {
                    const lane = findLane(p, prov);
                    const lv = laneView(lane, p, locale);
                    return (
                      <div key={prov} style={{ minWidth: 0 }}>
                        <span className={`eq-lane ${lv.tone}`} title={lv.label || undefined}>
                          <span className="eq-lane-dot" aria-hidden="true" />
                          {lv.label && <span>{lv.label}</span>}
                        </span>
                      </div>
                    );
                  })}

                  <div className="eq-row-actions" onClick={(e) => e.stopPropagation()}>
                    {isBusyCouncil ? (
                      <span className="eq-lane live" style={{ background: 'var(--eq-card)', border: '1px solid var(--eq-line)' }}>
                        <span className="eq-lane-dot" aria-hidden="true" />
                        <span>{t('Consultando 2 IAs…', 'Asking 2 AIs…')}</span>
                      </span>
                    ) : (
                      <>
                        {p.repo_path && connectedProviders.length > 0 && (
                          <button
                            type="button"
                            className="eq-btn soft sm"
                            style={{ padding: '4px 8px', fontSize: 11.5 }}
                            title={
                              targetNext === 'any'
                                ? t('Passar bastão…', 'Hand off…')
                                : t(`Passar para ${providerName(targetNext, 'pt')}…`, `Hand off to ${providerName(targetNext, 'en')}…`)
                            }
                            onClick={() => openHandoffForm(p, undefined, targetNext)}
                          >
                            {t('Bastão', 'Hand off')}
                          </button>
                        )}
                        {p.repo_path && (
                          <button
                            type="button"
                            className="eq-btn soft sm"
                            style={{ padding: '4px 8px', fontSize: 11.5 }}
                            title={t(
                              'Duas outras IAs revisam este trabalho de forma independente. Somente leitura.',
                              'Two other AIs check this work independently. Read-only.'
                            )}
                            onClick={() => handleRunCouncil(p, true)}
                          >
                            {t('Revisar', 'Review')}
                          </button>
                        )}
                      </>
                    )}
                  </div>
                </div>
              );
            })}

            {!queryNorm && idleProjects.length > 0 && activeProjects.length > 0 && (
              <div className="eq-matrix-foot" style={{ background: 'transparent' }}>
                <span>
                  {showIdleProjects
                    ? t(`Mostrando todos os ${allProjects.length} projetos`, `Showing all ${allProjects.length} projects`)
                    : tn(idleProjects.length, ['projeto parado', 'projetos parados'], ['quiet project', 'quiet projects'])}
                </span>
                <button
                  type="button"
                  className="eq-btn ghost sm"
                  onClick={() => setShowIdleProjects((v) => !v)}
                >
                  {showIdleProjects ? t('Ocultar', 'Hide') : t('Mostrar', 'Show')}
                </button>
              </div>
            )}
          </div>
        )}
      </section>

      {/* 4. CALM 1-LINE SAVINGS FOOTER BAR (reconciled to the cent; opportunity chip ONLY when > 0) */}
      <section className="eq-save-footer" aria-label={t('Resumo de economia', 'Savings summary')}>
        <button
          type="button"
          className="eq-save-footer-main"
          onClick={() => setSavingsDrawerOpen(true)}
        >
          <span style={{ fontSize: 13, color: 'var(--eq-ink-2)' }}>
            {t('Economizado em 30 dias:', 'Saved in 30 days:')}
          </span>
          <span
            className={`eq-save-footer-val ${savings.totalSavedUsd < 0 ? 'is-neg' : savings.totalSavedUsd === 0 ? 'is-zero' : ''}`}
          >
            {econStatus === 'loading'
              ? '…'
              : econStatus === 'error'
                ? '—'
                : fmtMoney(savings.displayTotal, currency, 1, { decimals: 2 })}
          </span>
          <span style={{ fontSize: 11.5, color: 'var(--eq-ink-4)' }}>
            {t('(estimativa líquida)', '(net estimate)')}
          </span>
        </button>

        <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
          {econStatus === 'ready' && topOpportunity && potentialMoreUsd > 0 && (
            <button
              type="button"
              className="eq-btn soft sm"
              onClick={() => handleOpportunityAction(topOpportunity)}
              title={t(topOpportunity.title_pt, topOpportunity.title_en || topOpportunity.title_pt)}
            >
              +{fmtMoney(potentialMoreUsd, currency, usdToBrl)}
              {t('/mês', '/mo')} · {opportunityButtonLabel(topOpportunity.action_kind)}
            </button>
          )}
          <button
            type="button"
            className="eq-btn ghost sm"
            onClick={() => setSavingsDrawerOpen(true)}
          >
            {t('Ver custos', 'View breakdown')} <ArrowRight size={12} aria-hidden="true" />
          </button>
        </div>
      </section>

      {/* =========================================================
          IN-PLACE SAVINGS DRAWER (Reconciled to the cent!)
          ========================================================= */}
      <Overlay
        open={savingsDrawerOpen}
        onClose={() => setSavingsDrawerOpen(false)}
        variant="drawer"
        ariaLabel={t('Detalhes da economia', 'Savings breakdown')}
      >
        <div className="st-drawer-head">
          <h3 className="st-drawer-title">{t('Economia nos últimos 30 dias', 'Savings in the last 30 days')}</h3>
          <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setSavingsDrawerOpen(false)}>
            <X size={14} />
          </button>
        </div>
        <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 16 }}>
          <div className="st-panel-pad">
            <div
              style={{
                fontSize: 28,
                fontWeight: 600,
                letterSpacing: '-0.03em',
                color:
                  savings.totalSavedUsd > 0
                    ? 'var(--eq-ok)'
                    : savings.totalSavedUsd < 0
                      ? 'var(--eq-fail)'
                      : 'var(--eq-ink-1)',
              }}
            >
              {fmtMoney(savings.displayTotal, currency, 1, { decimals: 2 })}
            </div>
            <div style={{ fontSize: 12.5, color: 'var(--eq-ink-3)', marginTop: 2 }}>
              {t('Economia líquida atribuída ao Equinox (estimativa)', 'Net savings attributed to Equinox (estimate)')}
            </div>
            <div style={{ marginTop: 14, display: 'flex', flexDirection: 'column', gap: 8, fontSize: 13 }}>
              <div style={{ display: 'flex', justifyContent: 'space-between' }}>
                <span style={{ color: 'var(--eq-ink-2)' }}>{t('Pequenas tarefas feitas na sua GPU', 'Small jobs done on your own GPU')}</span>
                <strong className="mono">{fmtMoney(savings.displayLocalGross, currency, 1, { decimals: 2 })}</strong>
              </div>
              {savings.displayShadowAndShared > 0 && (
                <div style={{ display: 'flex', justifyContent: 'space-between' }}>
                  <span style={{ color: 'var(--eq-ink-2)' }}>{t('Shadow Copilot & memória compartilhada', 'Shadow Copilot & shared memory')}</span>
                  <strong className="mono">{fmtMoney(savings.displayShadowAndShared, currency, 1, { decimals: 2 })}</strong>
                </div>
              )}
              <div style={{ display: 'flex', justifyContent: 'space-between' }}>
                <span style={{ color: 'var(--eq-ink-2)' }}>{t('Menos ruído enviado às suas IAs', 'Less noise sent to your AIs')}</span>
                <strong className="mono">{fmtMoney(savings.displayCliFilter, currency, 1, { decimals: 2 })}</strong>
              </div>
              {savings.displayReviewRework > 0 && (
                <div style={{ display: 'flex', justifyContent: 'space-between' }}>
                  <span style={{ color: 'var(--eq-ink-2)' }}>{t('Revisão e retrabalho descontados', 'Review and rework deducted')}</span>
                  <strong className="mono" style={{ color: 'var(--eq-ink-2)' }}>−{fmtMoney(savings.displayReviewRework, currency, 1, { decimals: 2 })}</strong>
                </div>
              )}
              <div style={{ display: 'flex', justifyContent: 'space-between' }}>
                <span style={{ color: 'var(--eq-ink-2)' }}>{t('Energia que sua GPU gastou', 'Electricity your GPU used')}</span>
                <strong className="mono" style={{ color: 'var(--eq-ink-2)' }}>−{fmtMoney(savings.displayPower, currency, 1, { decimals: 2 })}</strong>
              </div>
            </div>
          </div>

          {econ && (
            <div className="st-panel-pad" style={{ fontSize: 13, color: 'var(--eq-ink-2)', lineHeight: 1.55 }}>
              {t(
                `Seus planos custam ${fmtMoney(econ.monthly_subscriptions_usd, currency, usdToBrl)} por mês. Em preço avulso de API, o trabalho deste mês custaria ${fmtMoney(econ.api_equivalent_usd, currency, usdToBrl)}${econ.roi_multiplier > 1 ? ` — cerca de ${econ.roi_multiplier.toFixed(1)}× mais.` : '.'}`,
                `Your plans cost ${fmtMoney(econ.monthly_subscriptions_usd, currency, usdToBrl)} a month. At pay-per-token API prices, this month's work would cost ${fmtMoney(econ.api_equivalent_usd, currency, usdToBrl)}${econ.roi_multiplier > 1 ? ` — about ${econ.roi_multiplier.toFixed(1)}× more.` : '.'}`
              )}
            </div>
          )}

          {econ && econ.opportunities.length > 0 && (
            <div>
              <div className="st-section-label" style={{ marginBottom: 8 }}>
                {t('Formas de economizar mais', 'Ways to save more')}
              </div>
              <div className="st-panel">
                {econ.opportunities.map((opp) => (
                  <div key={opp.id} className="st-row">
                    <div style={{ minWidth: 0 }}>
                      <div className="st-row-title">{t(opp.title_pt, opp.title_en || opp.title_pt)}</div>
                      <div className="st-row-sub">
                        +{fmtMoney(opp.est_monthly_usd, currency, usdToBrl)}{t('/mês', '/mo')} · {t(opp.detail_pt, opp.detail_en || opp.detail_pt)}
                      </div>
                    </div>
                    <button
                      type="button"
                      className="eq-btn soft sm"
                      onClick={() => handleOpportunityAction(opp)}
                    >
                      {opportunityButtonLabel(opp.action_kind)}
                    </button>
                  </div>
                ))}
              </div>
            </div>
          )}

          <div>
            <button
              type="button"
              className="eq-btn ghost sm"
              onClick={() => {
                setSavingsDrawerOpen(false);
                onNavigate('health');
                onOpenHealthDrawer('economics');
              }}
            >
              {t('Abrir relatório completo de custos', 'Open full cost report')} <ArrowRight size={12} />
            </button>
          </div>
        </div>
      </Overlay>

      {/* =========================================================
          "N MORE" NEEDS DRAWER (Full list + file details)
          ========================================================= */}
      <Overlay
        open={moreNeedsOpen}
        onClose={() => setMoreNeedsOpen(false)}
        variant="drawer"
        ariaLabel={t('Todos os avisos e sugestões', 'All items and suggestions')}
      >
        <div className="st-drawer-head">
          <h3 className="st-drawer-title">
            {t('Avisos e sugestões', 'Items and suggestions')} ({scopedNeeds.all.length})
          </h3>
          <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setMoreNeedsOpen(false)}>
            <X size={14} />
          </button>
        </div>
        <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
          {scopedNeeds.urgent.length > 0 && (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
              <div className="st-section-label">
                {t('Precisa da sua decisão', 'Needs your decision')} ({scopedNeeds.urgent.length})
              </div>
              {scopedNeeds.urgent.map((card) => (
                <div
                  key={card.id}
                  className={`eq-need ${card.tone === 'need' ? 'is-need' : card.tone === 'fail' ? 'is-fail' : ''}`}
                >
                  <div className="eq-need-kicker">
                    <span className={`eq-dot ${card.tone === 'fail' ? 'red' : card.tone === 'need' ? 'amber' : 'gray'}`} />
                    <span>{card.kicker}</span>
                  </div>
                  <div className="eq-need-title">{card.title}</div>
                  {card.detailPaths && (
                    <div style={{ fontSize: 12, color: 'var(--eq-ink-3)', wordBreak: 'break-word' }}>
                      {card.detailPaths}
                    </div>
                  )}
                  <div className="eq-need-actions">
                    <button
                      type="button"
                      className="eq-btn sm primary"
                      onClick={() => handleNeedAction(card)}
                    >
                      {card.actionLabel}
                    </button>
                  </div>
                </div>
              ))}
            </div>
          )}

          {scopedNeeds.suggestions.length > 0 && (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
              <div className="st-section-label">
                {t('Sugestões opcionais', 'Optional suggestions')} ({scopedNeeds.suggestions.length})
              </div>
              {scopedNeeds.suggestions.map((card) => (
                <div key={card.id} className="eq-need">
                  <div className="eq-need-kicker">
                    <span className="eq-dot gray" />
                    <span>{card.kicker}</span>
                  </div>
                  <div className="eq-need-title">{card.title}</div>
                  {card.detailPaths && (
                    <div style={{ fontSize: 12, color: 'var(--eq-ink-3)', wordBreak: 'break-word' }}>
                      {card.detailPaths}
                    </div>
                  )}
                  <div className="eq-need-actions">
                    <button
                      type="button"
                      className="eq-btn sm soft"
                      onClick={() => handleNeedAction(card)}
                    >
                      {card.actionLabel}
                    </button>
                  </div>
                </div>
              ))}
            </div>
          )}
        </div>
      </Overlay>

      {/* =========================================================
          PROJECT EXECUTIVE SLIDE-OVER DRAWER (Summary · Review · Notes · Find code)
          ========================================================= */}
      <Overlay
        open={Boolean(selectedProject)}
        onClose={closeProjectDrawer}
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
                  {selectedProject.providers.map((pr) => providerName(pr, locale)).join(' · ')}
                </div>
              </div>
              <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={closeProjectDrawer}>
                <X size={14} />
              </button>
            </div>

            <div style={{ padding: '10px 20px', background: 'var(--eq-card)', borderBottom: '1px solid var(--eq-line)', display: 'flex', flexDirection: 'column', gap: 10 }}>
              {selectedProject.repo_path && (
                <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                  <button
                    type="button"
                    className="eq-btn soft sm"
                    onClick={() => openHandoffForm(selectedProject)}
                  >
                    <Send size={12} />{' '}
                    {nextRec.unavailable
                      ? t('Passar o bastão…', 'Hand off…')
                      : t(`Passar para ${nextRec.name}…`, `Hand off to ${nextRec.name}…`)}
                  </button>
                  <button
                    type="button"
                    className="eq-btn soft sm"
                    disabled={isOpBusyForSelected('rev_council')}
                    onClick={() => handleRunCouncil(selectedProject, false)}
                  >
                    <ShieldCheck size={12} />{' '}
                    {isOpBusyForSelected('rev_council')
                      ? t('Consultando 2 IAs…', 'Asking 2 AIs…')
                      : t('Segunda opinião', 'Second opinion')}
                  </button>
                </div>
              )}

              <div className="eq-seg">
                <button className={`eq-seg-btn ${drawerTab === 'summary' ? 'active' : ''}`} onClick={() => setDrawerTab('summary')}>
                  {t('Resumo', 'Summary')}
                </button>
                <button className={`eq-seg-btn ${drawerTab === 'review' ? 'active' : ''}`} onClick={() => setDrawerTab('review')}>
                  {t('Revisão', 'Review')}
                </button>
                <button className={`eq-seg-btn ${drawerTab === 'wiki' ? 'active' : ''}`} onClick={() => setDrawerTab('wiki')}>
                  {t('Notas', 'Notes')} ({wikiPages.length})
                </button>
                <button className={`eq-seg-btn ${drawerTab === 'codemap' ? 'active' : ''}`} onClick={() => setDrawerTab('codemap')}>
                  {t('Buscar código', 'Find code')}
                </button>
              </div>
            </div>

            <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              {/* R2-P1-05 + R2-P2-03: Inline Copy banner scoped strictly to exact projectKey & visible across ALL drawer tabs */}
              {lastSavedHandoff && lastSavedHandoff.projectKey === projKey(selectedProject) && (
                <div
                  className="st-panel-pad"
                  role="status"
                  style={{
                    display: 'flex',
                    alignItems: 'center',
                    justifyContent: 'space-between',
                    gap: 10,
                    flexWrap: 'wrap',
                    borderColor: 'rgba(0, 102, 255, 0.28)',
                    background: 'var(--eq-blue-soft)',
                  }}
                >
                  <span style={{ fontSize: 12.5, fontWeight: 500, color: 'var(--eq-ink-1)' }}>
                    {t(
                      `Bastão salvo para ${lastSavedHandoff.target}.`,
                      `Handoff saved for ${lastSavedHandoff.target}.`
                    )}
                  </span>
                  <div style={{ display: 'inline-flex', gap: 6 }}>
                    <button
                      type="button"
                      className="eq-btn primary sm"
                      onClick={() => handleCopyPendingHandoff(null, lastSavedHandoff.prompt)}
                    >
                      <Copy size={12} aria-hidden="true" /> {t('Copiar prompt', 'Copy prompt')}
                    </button>
                    <button
                      type="button"
                      className="st-icon-btn"
                      aria-label={t('Dispensar', 'Dismiss')}
                      onClick={() => setLastSavedHandoff(null)}
                    >
                      <X size={12} />
                    </button>
                  </div>
                </div>
              )}

              {/* TAB A: SUMMARY */}
              {drawerTab === 'summary' && (
                <>
                  {activeBlocker && activeBlocker.kind === 'needs_you' && (() => {
                    const attnSess =
                      selectedProject.sessions.find((s) => s.state === 'needs_attention') ??
                      selectedProject.sessions[0];
                    const detailLine = t(
                      activeBlocker.detail_pt,
                      activeBlocker.detail_en || activeBlocker.detail_pt
                    );
                    return (
                      <div
                        className="st-panel-pad"
                        style={{
                          background: 'var(--eq-need-bg)',
                          borderColor: 'var(--eq-need-line)',
                          display: 'flex',
                          flexDirection: 'column',
                          gap: 8,
                        }}
                      >
                        <div style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 12, fontWeight: 600, color: 'var(--eq-need)' }}>
                          <span className="eq-dot amber" aria-hidden="true" />
                          <span>
                            {attnSess
                              ? t(
                                  `${providerName(attnSess.provider, locale)} precisa de atenção`,
                                  `${providerName(attnSess.provider, locale)} needs attention`
                                )
                              : t('Atenção necessária', 'Attention needed')}
                          </span>
                        </div>
                        {attnSess?.title && (
                          <div style={{ fontSize: 14, fontWeight: 600, color: 'var(--eq-ink-1)', lineHeight: 1.4 }}>
                            {attnSess.title}
                          </div>
                        )}
                        <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', lineHeight: 1.4 }}>
                          {detailLine || localizeSessionReason(attnSess?.state_reason) || localizeProjectHeadline(selectedProject)}
                        </div>
                        <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap', marginTop: 2 }}>
                          <button
                            type="button"
                            className="eq-btn primary sm"
                            onClick={() => {
                              closeProjectDrawer();
                              onNavigate('flow');
                            }}
                          >
                            {t('Abrir no Fluxo', 'Open in Flow')} <ArrowRight size={12} aria-hidden="true" />
                          </button>
                          {selectedProject.repo_path && (
                            <button
                              type="button"
                              className="eq-btn soft sm"
                              onClick={() => openHandoffForm(selectedProject, undefined, undefined, attnSess?.id)}
                            >
                              <Send size={12} aria-hidden="true" /> {t('Passar bastão…', 'Hand off…')}
                            </button>
                          )}
                        </div>
                      </div>
                    );
                  })()}

                  <div className="st-panel-pad">
                    <div style={{ fontSize: 15, fontWeight: 600 }}>
                      {localizeProjectHeadline(selectedProject)}
                    </div>
                    <div style={{ fontSize: 13, color: 'var(--eq-ink-2)', marginTop: 4 }}>
                      {tn(selectedProject.sessions.length, ['sessão ativa', 'sessões ativas'], ['active session', 'active sessions'])} ·{' '}
                      {tn(selectedProject.recent_deliveries.length, ['entrega na GPU local', 'entregas na GPU local'], ['local GPU run', 'local GPU runs'])}
                    </div>
                    {selectedProject.repo_path && (
                      <div className="mono" style={{ fontSize: 12, color: 'var(--eq-ink-3)', marginTop: 8 }}>
                        {selectedProject.repo_path}
                      </div>
                    )}
                  </div>

                  {selectedProject.pending_handoff && (
                    <div className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                      <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 8 }}>
                        <span className="st-section-label">
                          {t('Bastão', 'Handoff')} ({providerName(selectedProject.pending_handoff.source_provider, locale)} → {providerName(selectedProject.pending_handoff.target_provider, locale)})
                        </span>
                        <button
                          type="button"
                          className="eq-btn primary sm"
                          onClick={() =>
                            handleCopyPendingHandoff(
                              selectedProject.pending_handoff!.id,
                              selectedProject.pending_handoff!.resume_prompt
                            )
                          }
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
                              {providerName(s.provider, locale)} · {localizeSessionReason(s.state_reason)}
                            </div>
                            <div className="st-row-sub st-clamp-2">{s.title}</div>
                          </div>
                          {s.obese && <span className="eq-pill amber">{t('Longa', 'Long')}</span>}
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
                              {providerName(wo.assigned_engine, locale)} · {fmtTime(wo.created_at)}
                              {wo.frontier_tokens_saved > 0 ? ` · ~${fmtTokens(wo.frontier_tokens_saved)} tok` : ''}
                            </div>
                          </div>
                          <span className="eq-pill gray">{wo.status}</span>
                        </div>
                      ))}
                    </div>
                  )}
                </>
              )}

              {/* TAB B: REVIEW + PRE-COMMIT GUARD (moved cleanly into Review tab!) */}
              {drawerTab === 'review' && (
                <>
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
                          <div style={{ fontSize: 13, fontWeight: 600, display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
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
                                    ? t('Ativo', 'Active')
                                    : guardStatus?.installed
                                      ? t('Inalcançável', 'Unreachable')
                                      : t('Desligado', 'Off')}
                            </span>
                          </div>
                          <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                            {t(
                              'Bloqueia segredos, SQL sem WHERE e .skip/.only antes do commit.',
                              'Blocks added secrets, unguarded SQL, and .skip/.only before commit.'
                            )}
                          </div>
                        </div>
                      </div>
                      <div style={{ display: 'flex', gap: 6, flexShrink: 0 }}>
                        {guardStatusState === 'error' && selectedProject.repo_path && (
                          <button
                            type="button"
                            className="eq-btn ghost sm"
                            disabled={guardBusyForSelected}
                            onClick={() => fetchGuardStatusForRepo(projKey(selectedProject), selectedProject.repo_path!)}
                          >
                            {t('Tentar de novo', 'Retry')}
                          </button>
                        )}
                        <button
                          type="button"
                          className="eq-btn ghost sm"
                          disabled={guardBusyForSelected}
                          onClick={handleQuickGuardScan}
                        >
                          {t('Escanear', 'Scan')}
                        </button>
                        <button
                          type="button"
                          className={`eq-btn sm ${guardStatus?.installed && guardStatus?.reachable ? 'soft' : 'primary'}`}
                          disabled={guardBusyForSelected || guardStatusState !== 'ready' || !guardStatus}
                          onClick={handleToggleGuardHook}
                        >
                          {guardStatus?.installed && guardStatus?.reachable
                            ? t('Desativar', 'Turn off')
                            : t('Ativar', 'Turn on')}
                        </button>
                      </div>
                    </div>
                  )}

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
                            {guardReport.passed ? t('Passou', 'Passed') : t('Bloqueado', 'Blocked')}
                          </span>
                          <span className={`eq-pill ${guardReport.coverage_complete ? 'gray' : 'amber'}`}>
                            {guardReport.coverage_complete
                              ? t('Cobertura completa', 'Complete coverage')
                              : t('Cobertura parcial', 'Partial coverage')}
                          </span>
                          <span style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                            {tn(guardReport.files_scanned, ['arquivo', 'arquivos'], ['file', 'files'])}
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
                      {guardReport.risks.map((r, idx) => (
                        <div key={idx} style={{ fontSize: 12.5, color: 'var(--eq-red)' }}>! {r}</div>
                      ))}
                      {guardReport.warnings.map((w, idx) => (
                        <div key={idx} style={{ fontSize: 12, color: 'var(--eq-amber)' }}>• {w}</div>
                      ))}
                      {guardReport.passed && guardReport.risks.length === 0 && guardReport.warnings.length === 0 && (
                        <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)' }}>
                          {t(
                            'Nenhum segredo, SQL destrutiva ou teste desativado encontrado.',
                            'No added secrets, destructive SQL, or skipped tests found.'
                          )}
                        </div>
                      )}
                    </div>
                  )}

                  {selectedProject.repo_path ? (
                    <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                      <button
                        className="eq-btn primary sm"
                        disabled={isOpBusyForSelected('rev_council')}
                        onClick={() => handleRunCouncil(selectedProject, false)}
                      >
                        <ShieldCheck size={13} />{' '}
                        {isOpBusyForSelected('rev_council')
                          ? t('Consultando 2 IAs…', 'Asking 2 AIs…')
                          : t('Segunda opinião (2 IAs)', 'Second opinion (2 AIs)')}
                      </button>
                      <button
                        className="eq-btn soft sm"
                        disabled={isOpBusyForSelected('rev_local')}
                        onClick={() => handleGenerateReview('local')}
                      >
                        {isOpBusyForSelected('rev_local') ? t('Revisando…', 'Reviewing…') : t('GPU local', 'Local GPU')}
                      </button>
                      <button
                        className="eq-btn soft sm"
                        disabled={isOpBusyForSelected('rev_codex')}
                        onClick={() => handleGenerateReview('codex')}
                      >
                        {isOpBusyForSelected('rev_codex') ? t('Rodando…', 'Running…') : t('Só Codex', 'Codex only')}
                      </button>
                    </div>
                  ) : (
                    <div className="eq-empty">
                      {t('Pasta do repositório indisponível.', 'Repository path unavailable.')}
                    </div>
                  )}

                  {councilResult && (
                    <div className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
                      <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                        <span className="st-section-label">
                          {t(
                            `Votos independentes · ${councilResult.coverage_pct ?? 100}% do diff`,
                            `Independent votes · ${councilResult.coverage_pct ?? 100}% of diff`
                          )}
                        </span>
                        {councilResult.notified_author && (
                          <span className="eq-pill blue">{t('Autor avisado', 'Author notified')}</span>
                        )}
                      </div>
                      <div className="eq-council-votes">
                        {councilResult.votes.map((v) => (
                          <span
                            key={v.reviewer}
                            className={`eq-pill ${v.verdict === 'safe' ? 'green' : v.verdict === 'blocker' ? 'red' : 'amber'}`}
                          >
                            {providerName(v.reviewer, locale)}: {v.verdict} ({(v.duration_ms / 1000).toFixed(1)}s)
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
                              ? t('Problema encontrado', 'Problem found')
                              : t('Conferir pontos', 'Check watchpoints')}
                        </span>
                        <span className="mono" style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                          {tn(liveReview.files_changed, ['arquivo', 'arquivos'], ['file', 'files'])} · +{liveReview.lines_added}/−{liveReview.lines_removed}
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
                            disabled={isOpBusyForSelected('req_fix')}
                            onClick={() => handleRequestFix(liveReview.id)}
                          >
                            <Send size={12} />{' '}
                            {isOpBusyForSelected('req_fix')
                              ? t('Enviando…', 'Sending…')
                              : t('Pedir correção ao autor', 'Ask author to fix')}
                          </button>
                        )}
                        {liveReview.approved ? (
                          <span className="eq-pill green"><Check size={12} /> {t('Aprovado', 'Approved')}</span>
                        ) : (
                          <button className="eq-btn primary sm" onClick={() => handleApproveReview(liveReview.id)}>
                            <Check size={12} /> {t('Aprovar', 'Approve')}
                          </button>
                        )}
                      </div>
                    </div>
                  ) : (
                    <div className="eq-empty">
                      {t(
                        'Peça uma segunda opinião para duas IAs independentes revisarem suas mudanças em modo somente leitura.',
                        'Ask for a second opinion so two independent AIs review your changes read-only.'
                      )}
                    </div>
                  )}
                </>
              )}

              {/* TAB C: NOTES (.equinox/wiki/) */}
              {drawerTab === 'wiki' && (
                <>
                  <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 8 }}>
                    <span style={{ fontSize: 13, color: 'var(--eq-ink-2)' }}>
                      {t('Notas vivas em ', 'Living notes in ')}
                      <span className="mono">.equinox/wiki/</span>
                    </span>
                    {selectedProject.repo_path && (
                      <button
                        className="eq-btn primary sm"
                        disabled={isOpBusyForSelected('wiki')}
                        onClick={handleCompileWiki}
                      >
                        <BookOpen size={12} /> {isOpBusyForSelected('wiki') ? t('Atualizando…', 'Updating…') : t('Atualizar notas', 'Update notes')}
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
                        'Ainda não há notas compiladas para este projeto. Clique em "Atualizar notas" para gerar na sua GPU.',
                        'No project notes compiled yet. Click "Update notes" to generate them on your local GPU.'
                      )}
                    </div>
                  )}
                </>
              )}

              {/* TAB D: FIND CODE */}
              {drawerTab === 'codemap' && (
                <>
                  {selectedProject.repo_path ? (
                    <>
                      <div style={{ display: 'flex', gap: 8 }}>
                        <form onSubmit={handleSearchSymbol} style={{ display: 'flex', gap: 8, flex: 1 }}>
                          <input
                            className="eq-input mono"
                            placeholder={t('Buscar função, tipo ou rota…', 'Search function, type, or route…')}
                            value={symQuery}
                            onChange={(e) => setSymQuery(e.target.value)}
                          />
                          <button className="eq-btn primary sm" type="submit" disabled={isOpBusyForSelected('sym')}>
                            <Search size={12} /> {t('Buscar', 'Search')}
                          </button>
                        </form>
                        <button className="eq-btn soft sm" onClick={handleBuildCodeMap} disabled={isOpBusyForSelected('map')}>
                          <Code2 size={12} /> {isOpBusyForSelected('map') ? '…' : t('Gerar mapa', 'Build map')}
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
                            {t('Salvo em', 'Saved to')} <span className="mono">{codeMap.map_path}</span> (
                            {tn(codeMap.files_scanned, ['arquivo', 'arquivos'], ['file', 'files'])} ·{' '}
                            {tn(codeMap.symbols_indexed, ['símbolo', 'símbolos'], ['symbol', 'symbols'])})
                          </div>
                          <pre className="eq-code-box" style={{ maxHeight: 320 }}>{codeMap.markdown_preview}</pre>
                        </div>
                      )}
                    </>
                  ) : (
                    <div className="eq-empty">{t('Pasta do repositório indisponível.', 'Repository path unavailable.')}</div>
                  )}
                </>
              )}
            </div>
          </>
        )}
      </Overlay>

      {/* MODAL: Ask Your AIs */}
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
          <div className="eq-seg" style={{ alignSelf: 'flex-start', flexWrap: 'wrap' }}>
            {(['auto', 'local', 'claude', 'codex', 'gemini'] as const).map((m) => {
              const qSnap =
                m === 'claude' || m === 'codex' || m === 'gemini'
                  ? resolveProviderQuotaSnapshot(m, adaptive, topology)
                  : null;
              const isOut = isProviderQuotaExhausted(qSnap);
              return (
                <button
                  key={m}
                  type="button"
                  disabled={isOut}
                  className={`eq-seg-btn ${askMode === m ? 'active' : ''}`}
                  style={isOut ? { opacity: 0.48, cursor: 'not-allowed' } : undefined}
                  title={
                    isOut
                      ? t(
                          `${providerName(m, locale)} atingiu o limite semanal (${qSnap?.usedPct ?? 100}%)`,
                          `${providerName(m, locale)} reached its weekly limit (${qSnap?.usedPct ?? 100}%)`
                        )
                      : undefined
                  }
                  onClick={() => setAskMode(m)}
                >
                  {m === 'auto' ? t('Automático', 'Auto') : providerName(m, locale)}
                  {isOut ? ` (${qSnap?.usedPct ?? 100}%)` : ''}
                </button>
              );
            })}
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
              placeholder={t('Peça uma explicação, revisão ou ideia…', 'Ask for an explanation, review, or idea…')}
              value={askPrompt}
              onChange={(e) => setAskPrompt(e.target.value)}
              data-autofocus
            />
            <button className="eq-btn primary" type="submit" disabled={asking || askModeExhausted}>
              <Send size={13} /> {asking ? '…' : t('Enviar', 'Send')}
            </button>
          </form>
        </div>
      </Overlay>

      {/* MODAL: Prefilled Handoff Form (Next step REQUIRED + autofocused per Critic §2.3) */}
      <Overlay
        open={handoffOpen}
        onClose={closeHandoffModal}
        variant="modal"
        ariaLabel={t('Passar o bastão', 'Hand off session')}
      >
        <div className="st-drawer-head">
          <h3 className="st-drawer-title">{t('Passar o bastão para outra IA', 'Hand off to another AI')}</h3>
          <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={closeHandoffModal}>
            <X size={14} />
          </button>
        </div>
        <form
          className="st-modal-body"
          onSubmit={handleSaveHandoff}
          onKeyDown={(e) => {
            if ((e.metaKey || e.ctrlKey) && e.key === 'Enter' && !savingHf && hfNext.trim()) {
              e.preventDefault();
              e.currentTarget.requestSubmit();
            }
          }}
          style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 10 }}
        >
          {/* Cycle 3 + P1-07: Context-Verified Handoff Preview Strip (strict canonical repo + live TopologySessionBrief branch) */}
          {(() => {
            const { branch, dirtyCount } = resolveVerifiedHandoffContext();
            return (
              <div className="eq-handoff-preview" aria-label={t('Contexto verificado do bastão', 'Verified handoff context')}>
                <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
                  <span style={{ fontWeight: 600, color: 'var(--eq-ink-1)' }}>
                    {providerName(hfFrom, locale)} →{' '}
                    {hfTo === 'any' ? t('Qualquer IA conectada', 'Any connected AI') : providerName(hfTo, locale)}
                  </span>
                  <span className={`eq-pill ${hfSessionId ? 'green' : 'gray'}`} style={{ fontSize: 10.5 }}>
                    {hfSessionId
                      ? t(`Sessão vinculada (${hfSessionId.slice(0, 8)})`, `Live session (${hfSessionId.slice(0, 8)})`)
                      : t('Bastão manual', 'Manual handoff')}
                  </span>
                </div>
                <div className="mono" style={{ fontSize: 11, color: 'var(--eq-ink-3)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                  {hfRepo.trim() || t('Informe a pasta do repositório abaixo', 'Enter repository path below')}
                  {branch ? ` · ${branch}` : ''}
                  {dirtyCount > 0 ? ` · ${tn(dirtyCount, ['arquivo aberto', 'arquivos abertos'], ['open file', 'open files'])}` : ''}
                </div>
              </div>
            );
          })()}

          <div className="eq-grid-2-resp" style={{ display: 'grid', gap: 8 }}>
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
          <div className="eq-grid-2-resp" style={{ display: 'grid', gap: 8 }}>
            <select
              className="eq-input"
              value={hfFrom}
              onChange={(e) => {
                setHfFrom(e.target.value as 'claude' | 'codex' | 'gemini');
                setHfSessionId(undefined);
              }}
            >
              <option value="claude">{t('Saindo de: Claude', 'From: Claude')}</option>
              <option value="codex">{t('Saindo de: Codex', 'From: Codex')}</option>
              <option value="gemini">{t('Saindo de: Antigravity', 'From: Antigravity')}</option>
            </select>
            <select
              className="eq-input"
              value={hfTo}
              onChange={(e) => setHfTo(e.target.value as 'claude' | 'codex' | 'gemini' | 'any')}
            >
              {(
                [
                  ['codex', 'Codex', setup.codex_connected],
                  ['claude', 'Claude', setup.claude_connected],
                  ['gemini', 'Antigravity', setup.gemini_connected],
                ] as const
              ).map(([provId, lbl, conn]) => {
                const qOut = conn && isProviderQuotaExhausted(resolveProviderQuotaSnapshot(provId, adaptive, topology));
                return (
                  <option key={provId} value={provId} disabled={!conn || qOut}>
                    {t(`Continuar em: ${lbl}`, `Continue on: ${lbl}`)}
                    {!conn
                      ? t(' (desconectado)', ' (disconnected)')
                      : qOut
                        ? t(' (limite semanal)', ' (at weekly limit)')
                        : ''}
                  </option>
                );
              })}
              <option value="any">{t('Qualquer IA conectada', 'Any connected AI')}</option>
            </select>
          </div>
          <input
            className="eq-input"
            placeholder={t('O que já foi feito (opcional)', 'What is already done (optional)')}
            value={hfDone}
            onChange={(e) => setHfDone(e.target.value)}
          />
          <textarea
            className="eq-textarea"
            data-autofocus
            required
            placeholder={t(
              'Próximo passo exato para a outra IA (obrigatório)',
              'Exact next step for the receiving AI (required)'
            )}
            value={hfNext}
            onChange={(e) => setHfNext(e.target.value)}
          />
          {hfPreviewOpen &&
            (hfPreviewError ? (
              <div
                role="alert"
                style={{
                  padding: '8px 10px',
                  borderRadius: 8,
                  border: '1px solid var(--eq-fail-line)',
                  background: 'rgba(220, 38, 38, 0.08)',
                  color: 'var(--eq-red)',
                  fontSize: 12,
                }}
              >
                {hfPreviewError}
              </div>
            ) : (
              <pre
                className="eq-code-box mono"
                style={{ margin: 0, fontSize: 11.5, maxHeight: 165, overflow: 'auto', whiteSpace: 'pre-wrap' }}
              >
                {hfPreviewLoading
                  ? t('Gerando prévia exata do prompt…', 'Generating exact handoff prompt preview…')
                  : hfServerPreview?.prompt || t('Preencha o projeto e a pasta para ver a prévia exata.', 'Enter project and repository path to generate exact preview.')}
              </pre>
            ))}
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
            <button
              type="button"
              className="eq-btn ghost sm"
              onClick={() => setHfPreviewOpen((v) => !v)}
            >
              {hfPreviewOpen ? t('Ocultar prévia', 'Hide preview') : t('Ver prompt gerado', 'Preview prompt')}
            </button>
            <div style={{ display: 'flex', gap: 8 }}>
              <button type="button" className="eq-btn soft" onClick={closeHandoffModal}>
                {t('Cancelar', 'Cancel')}
              </button>
              <button type="submit" className="eq-btn primary" disabled={savingHf || !hfNext.trim()}>
                <Check size={13} /> {savingHf ? t('Salvando…', 'Saving…') : t('Salvar bastão', 'Save handoff')}
              </button>
            </div>
          </div>
        </form>
      </Overlay>

      {/* Cycle 3: Visible Copy Fallback Modal when browser blocks clipboard access */}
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
                  `O navegador bloqueou a cópia automática. Pressione ${platformCopyShortcut()} para copiar o prompt abaixo:`,
                  `Your browser blocked automatic clipboard access. Press ${platformCopyShortcut()} to copy the prompt below:`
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
