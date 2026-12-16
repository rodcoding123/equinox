import { useEffect, useRef, useState } from 'react';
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
  AgoraSnapshot,
  api,
  ChatMessage,
  CodeMapSummary,
  CodeSymbol,
  EconomicsReport,
  fmtModelName,
  fmtMoney,
  fmtTime,
  fmtTokens,
  OverviewPayload,
  ProjectPulse,
  ReviewCard,
  SetupStatus,
  WikiPage,
} from '../api';
import { fetchCached, getCached, setCached } from '../cache';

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
  Codex: '#111111',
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
  const [agora, setAgora] = useState<AgoraSnapshot | null>(() => getCached('agora'));
  const [econ, setEcon] = useState<EconomicsReport | null>(() => getCached('economics:30'));
  const [summarizing, setSummarizing] = useState(false);
  const autoSummarizedRef = useRef(false);

  // Project Executive Slide-Over Drawer (ALL technical details stay tucked inside!)
  const [selectedProjName, setSelectedProjName] = useState<string | null>(null);
  const [drawerTab, setDrawerTab] = useState<'summary' | 'review' | 'wiki' | 'codemap'>('summary');
  const [wikiPages, setWikiPages] = useState<WikiPage[]>([]);
  const [activeWikiPage, setActiveWikiPage] = useState<string>('index.md');
  const [codeMap, setCodeMap] = useState<CodeMapSummary | null>(null);
  const [symQuery, setSymQuery] = useState('');
  const [symHits, setSymHits] = useState<CodeSymbol[]>([]);
  const [busyDrawer, setBusyDrawer] = useState<string | null>(null);
  const [liveReview, setLiveReview] = useState<ReviewCard | null>(null);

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
  const [hfDone, setHfDone] = useState('');
  const [hfNext, setHfNext] = useState('');
  const [savingHf, setSavingHf] = useState(false);

  useEffect(() => {
    fetchCached('agora', () => api.agoraGet(), { maxAgeMs: 25_000, force: refreshTick > 0 })
      .then((snap) => {
        setAgora(snap);
        if (snap.needs_gpu_summary && !autoSummarizedRef.current) {
          autoSummarizedRef.current = true;
          setSummarizing(true);
          api
            .agoraSummarize()
            .then((s) => {
              setCached('agora', s);
              setAgora(s);
            })
            .catch(() => {})
            .finally(() => setSummarizing(false));
        }
      })
      .catch(() => {});
    fetchCached('economics:30', () => api.economics(30), { maxAgeMs: 45_000 })
      .then(setEcon)
      .catch(() => {});
  }, [refreshTick]);

  const selectedProject: ProjectPulse | null =
    agora?.projects.find((p) => p.project === selectedProjName) ?? null;

  function openProjectDrawer(proj: ProjectPulse, initialTab: 'summary' | 'review' | 'wiki' | 'codemap' = 'summary') {
    setSelectedProjName(proj.project);
    setDrawerTab(initialTab);
    setLiveReview(proj.latest_review);
    setCodeMap(null);
    setSymHits([]);
    setSymQuery('');
    if (proj.repo_path) {
      api
        .wikiList(proj.repo_path)
        .then((r) => {
          setWikiPages(r.pages);
          setActiveWikiPage(r.pages[0]?.name ?? 'index.md');
        })
        .catch(() => setWikiPages([]));
    } else {
      setWikiPages([]);
    }
  }

  async function handleManualSummarize() {
    setSummarizing(true);
    try {
      const next = await api.agoraSummarize();
      setAgora(next);
      onToast('Resumos atualizados na GPU local.');
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Não foi possível resumir agora.');
    } finally {
      setSummarizing(false);
    }
  }

  async function handleClaimHandoff(id: string) {
    try {
      const res = await api.handoffClaim(id, 'dashboard');
      await navigator.clipboard?.writeText(res.markdown).catch(() => {});
      onToast('Prompt de retomada copiado para a área de transferência.');
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao copiar retomada.');
    }
  }

  async function handleGenerateReview(engine: 'local' | 'codex' | 'claude') {
    if (!selectedProject?.repo_path) return;
    setBusyDrawer(`rev_${engine}`);
    try {
      const card = await api.reviewGenerate({
        repo_path: selectedProject.repo_path,
        project: selectedProject.project,
        reviewer_engine: engine,
      });
      setLiveReview(card);
      onToast(`Revisão concluída via ${engine === 'local' ? 'GPU local' : engine}.`);
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao revisar diff.');
    } finally {
      setBusyDrawer(null);
    }
  }

  async function handleApproveReview(id: string) {
    try {
      await api.reviewApprove(id);
      setLiveReview((cur) => (cur ? { ...cur, approved: true } : cur));
      onToast('Revisão marcada como aprovada.');
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao aprovar.');
    }
  }

  async function handleCompileWiki() {
    if (!selectedProject?.repo_path) return;
    setBusyDrawer('wiki');
    try {
      const r = await api.wikiCompile(selectedProject.repo_path, true);
      onToast(r.message);
      const list = await api.wikiList(selectedProject.repo_path);
      setWikiPages(list.pages);
      setActiveWikiPage(list.pages[0]?.name ?? 'index.md');
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao compilar Wiki.');
    } finally {
      setBusyDrawer(null);
    }
  }

  async function handleBuildCodeMap() {
    if (!selectedProject?.repo_path) return;
    setBusyDrawer('map');
    try {
      const sum = await api.codemapBuild(selectedProject.repo_path);
      setCodeMap(sum);
      onToast(`Mapa indexado: ${sum.symbols_indexed} símbolos em ${sum.duration_ms}ms.`);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao mapear código.');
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
        project: hfProj.trim(),
        repo_path: hfRepo.trim(),
        source_provider: hfFrom,
        target_provider: hfTo,
        title: hfDone.trim() || `Bastão ${hfProj.trim()}`,
        pending_next_steps: hfNext.trim() || 'Continuar próxima etapa',
      });
      setHandoffOpen(false);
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
  const findQ = (p: string) => agora?.quotas.find((q) => q.provider === p);
  const claudeQ = findQ('claude');
  const codexQ = findQ('codex');
  const geminiQ = findQ('gemini');

  return (
    <div>
      {/* 1. PULSO DO MOMENTO — Answers "What's happening & which AI should I open?" in 2 seconds */}
      <div className="st-page-head">
        <div>
          <h1 className="st-h1">{agora?.pulse_headline_pt || 'Carregando panorama…'}</h1>
          <p className="st-sub">
            {agora?.recommended_ai_pt || 'Verificando assinaturas e GPU local…'}
          </p>
        </div>
        <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
          <button
            className="st-icon-btn"
            onClick={handleManualSummarize}
            disabled={summarizing}
            title="Resumir projetos agora na GPU local ($0)"
            aria-label="Resumir projetos na GPU"
          >
            <RefreshCw size={13} className={summarizing ? 'spin' : ''} />
          </button>
          <button className="eq-btn soft sm" onClick={() => setHandoffOpen(true)}>
            + Bastão
          </button>
          <button className="eq-btn primary sm" onClick={openAskModal}>
            <MessageSquare size={12} /> Perguntar às IAs
          </button>
        </div>
      </div>

      {/* 2. PRECISA DE VOCÊ AGORA — ONLY appears when genuine blockers/collisions/reviews exist */}
      {agora && agora.blockers.length > 0 && (
        <section className="st-section">
          <div className="st-section-head">
            <span className="st-section-label">Precisa de você agora</span>
          </div>
          <div className="st-panel">
            {agora.blockers.map((b) => (
              <div
                key={b.id}
                className="st-row"
                style={{
                  background: b.kind === 'collision' ? 'var(--eq-amber-bg)' : 'var(--eq-red-bg)',
                }}
              >
                <div className="st-row-left">
                  <div
                    className="st-row-icon"
                    style={{
                      background: '#ffffff',
                      color: b.kind === 'collision' ? 'var(--eq-amber)' : 'var(--eq-red)',
                    }}
                  >
                    <ShieldAlert size={15} />
                  </div>
                  <div style={{ minWidth: 0 }}>
                    <div className="st-row-title">{b.title_pt}</div>
                    <div className="st-row-sub">{b.detail_pt}</div>
                  </div>
                </div>
                <button
                  className="eq-btn soft sm"
                  onClick={() => {
                    if (b.kind === 'collision') {
                      onNavigate('flow');
                    } else {
                      const match = agora.projects.find((p) => p.project === b.project);
                      if (match) {
                        openProjectDrawer(match, b.kind === 'review' ? 'review' : 'summary');
                      }
                    }
                  }}
                >
                  {b.action_label}
                </button>
              </div>
            ))}
          </div>
        </section>
      )}

      {/* 3. SEUS PROJETOS AO VIVO — Clean 2-column Project Cards with GPU 1-line Portuguese summaries */}
      <section className="st-section">
        <div className="st-section-head">
          <span className="st-section-label">
            Seus projetos ao vivo {summarizing ? '· resumindo na GPU…' : ''}
          </span>
          <button className="eq-btn ghost sm" onClick={() => onNavigate('flow')}>
            Abrir mapa <ArrowRight size={12} />
          </button>
        </div>

        {!agora || agora.projects.length === 0 ? (
          <div className="st-panel-pad" style={{ textAlign: 'center', padding: '36px 20px' }}>
            <div style={{ fontSize: 15, fontWeight: 600 }}>Nenhum projeto ativo nas últimas horas</div>
            <div style={{ fontSize: 13, color: 'var(--eq-ink-3)', marginTop: 4 }}>
              Assim que você abrir Claude, Codex ou Antigravity em um repositório, o resumo limpo aparece aqui.
            </div>
            <button
              className="eq-btn primary sm"
              style={{ marginTop: 14 }}
              onClick={() => onNavigate('flow')}
            >
              Iniciar uma Partitura no Fluxo
            </button>
          </div>
        ) : (
          <div className="eq-grid-2">
            {agora.projects.map((p) => (
              <div
                key={p.project}
                className="st-panel-pad"
                style={{
                  cursor: 'pointer',
                  padding: '16px 18px',
                  display: 'flex',
                  flexDirection: 'column',
                  justifyContent: 'space-between',
                  gap: 12,
                  borderColor:
                    p.state === 'attention'
                      ? 'rgba(180, 83, 9, 0.35)'
                      : p.state === 'working'
                        ? 'rgba(0, 102, 255, 0.28)'
                        : 'var(--eq-line)',
                  transition: 'border-color 0.14s ease, transform 0.14s ease',
                }}
                onClick={() => openProjectDrawer(p, 'summary')}
              >
                <div>
                  <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8 }}>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 8, minWidth: 0 }}>
                      <FolderGit2 size={14} color="var(--eq-ink-2)" />
                      <strong style={{ fontSize: 15, letterSpacing: '-0.015em', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                        {p.project}
                      </strong>
                    </div>
                    <span
                      className={`eq-pill ${
                        p.state === 'attention'
                          ? 'amber'
                          : p.state === 'working'
                            ? 'blue'
                            : p.state === 'handoff'
                              ? 'green'
                              : 'gray'
                      }`}
                    >
                      {p.state_label_pt}
                    </span>
                  </div>

                  <div
                    className="st-clamp-2"
                    style={{
                      fontSize: 13.5,
                      fontWeight: 500,
                      color: 'var(--eq-ink-1)',
                      marginTop: 8,
                      lineHeight: 1.4,
                    }}
                  >
                    {p.headline_pt}
                  </div>
                  <div
                    style={{
                      fontSize: 12,
                      color: 'var(--eq-ink-3)',
                      marginTop: 4,
                      overflow: 'hidden',
                      textOverflow: 'ellipsis',
                      whiteSpace: 'nowrap',
                    }}
                  >
                    {p.status_pt}
                  </div>
                </div>

                <div
                  style={{
                    display: 'flex',
                    alignItems: 'center',
                    justifyContent: 'space-between',
                    gap: 8,
                    paddingTop: 10,
                    borderTop: '1px solid var(--eq-line)',
                    fontSize: 11.5,
                    color: 'var(--eq-ink-3)',
                  }}
                >
                  <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                    {p.providers.map((prov) => (
                      <span key={prov} style={{ display: 'inline-flex', alignItems: 'center', gap: 4, color: 'var(--eq-ink-2)', fontWeight: 500 }}>
                        <span
                          style={{
                            width: 6,
                            height: 6,
                            borderRadius: '50%',
                            background: PROVIDER_DOT[prov] ?? '#71717a',
                          }}
                        />
                        {prov}
                      </span>
                    ))}
                    {p.dirty_files_count > 0 && <span>· {p.dirty_files_count} arq.</span>}
                    {p.wiki_exists && <span style={{ color: 'var(--eq-green)' }}>· Wiki</span>}
                  </div>
                  <span className="mono">{p.last_active_label}</span>
                </div>
              </div>
            ))}
          </div>
        )}
      </section>

      {/* 4. DISCREET BOTTOM QUOTA & ECONOMY STRIP (Calm, compact, no giant dark wall!) */}
      <section className="st-section">
        <div className="st-section-head">
          <span className="st-section-label">
            Cota 5h & economia · {fmtTokens(agora?.tokens_saved_total ?? overview.stats.frontier_tokens_saved)} tokens poupados
            {econ && econ.api_equivalent_usd > 0
              ? ` · ROI ${econ.roi_multiplier.toFixed(1)}× (${fmtMoney(econ.api_equivalent_usd, econ.currency, econ.usd_to_brl)} API)`
              : ''}
          </span>
          <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
            <button
              className="eq-btn ghost sm"
              onClick={() => {
                onNavigate('health');
                onOpenHealthDrawer('economics');
              }}
            >
              Ver custos ($) <ArrowRight size={12} />
            </button>
            {agora && agora.gateway_recoverable_tokens >= 4000 && (
              <button
                className="eq-btn soft sm"
                onClick={() => {
                  onNavigate('health');
                  onOpenHealthDrawer('gateway');
                }}
              >
                <Sparkles size={12} /> {agora.gateway_servers_count} ferramentas no Turno 0 → Modo leve (-{fmtTokens(agora.gateway_recoverable_tokens)})
              </button>
            )}
          </div>
        </div>

        <div className="st-strip" style={{ marginBottom: 0 }}>
          {[
            {
              id: 'claude',
              name: 'Claude',
              connected: setup.claude_connected,
              pct: claudeQ?.usage_pct ?? 0,
              color: 'var(--eq-claude)',
              meta: claudeQ?.eta_minutes_to_limit != null ? `~${Math.round(claudeQ.eta_minutes_to_limit / 60)}h` : 'Livre',
              foot: claudeQ ? `${fmtTokens(claudeQ.five_hour_tokens)} / 5h` : 'Bloco 5h',
            },
            {
              id: 'codex',
              name: 'Codex',
              connected: setup.codex_connected,
              pct: codexQ?.usage_pct ?? 0,
              color: 'var(--eq-codex)',
              meta: codexQ?.eta_minutes_to_limit != null ? `~${Math.round(codexQ.eta_minutes_to_limit / 60)}h` : 'Livre',
              foot: codexQ ? `${fmtTokens(codexQ.five_hour_tokens)} / 5h` : 'Bloco 5h',
            },
            {
              id: 'gemini',
              name: 'Antigravity',
              connected: setup.gemini_connected,
              pct: geminiQ?.usage_pct ?? 0,
              color: 'var(--eq-gemini)',
              meta: geminiQ?.eta_minutes_to_limit != null ? `~${Math.round(geminiQ.eta_minutes_to_limit / 60)}h` : 'Livre',
              foot: geminiQ ? `${fmtTokens(geminiQ.five_hour_tokens)} / 5h` : 'Bloco 5h',
            },
            {
              id: 'local',
              name: 'GPU Local',
              connected: localReady,
              pct: localReady ? Math.min(100, Math.max(12, Math.round((overview.stats?.local_offload_ratio ?? 0.25) * 100))) : 0,
              color: 'var(--eq-local)',
              topRight:
                (overview.stats?.frontier_tokens_saved ?? 0) > 0
                  ? `~${fmtTokens(overview.stats!.frontier_tokens_saved)} tok`
                  : 'Pronta',
              meta:
                (overview.stats?.frontier_tokens_saved ?? 0) > 0
                  ? 'poupados · $0'
                  : 'Grátis ($0)',
              foot: fmtModelName(overview.engine.active_model || setup.active_local_model),
            },
          ].map((eng) => (
            <div
              key={eng.id}
              className="st-strip-cell"
              style={{ padding: '12px 15px' }}
              onClick={() => onOpenSettings(eng.id === 'local' ? 'local' : 'connections')}
            >
              <div className="st-cell-top" style={{ marginBottom: 7 }}>
                <span className="st-cell-name" style={{ fontSize: 12.5 }}>
                  <span className={`eq-dot ${eng.connected ? 'green' : 'gray'}`} />
                  {eng.name}
                </span>
                <span className="st-cell-meta">
                  {'topRight' in eng && eng.topRight ? eng.topRight : `${Math.round(eng.pct)}%`}
                </span>
              </div>
              <div className="st-track" style={{ marginBottom: 5 }}>
                <div
                  className="st-track-fill"
                  style={{
                    width: `${Math.max(eng.connected ? 3 : 0, Math.min(100, eng.pct))}%`,
                    background: eng.pct >= 80 ? 'var(--eq-red)' : eng.color,
                  }}
                />
              </div>
              <div className="st-cell-foot">
                <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', maxWidth: 130 }}>
                  {eng.foot}
                </span>
                <span>{eng.meta}</span>
              </div>
            </div>
          ))}
        </div>
      </section>

      {/* =========================================================
          SLIDE-OVER EXECUTIVE PROJECT DRAWER (All technical depth lives cleanly here!)
          ========================================================= */}
      {selectedProject && (
        <div className="st-backdrop" onClick={() => setSelectedProjName(null)}>
          <div className="st-drawer" role="dialog" aria-label={selectedProject.project} onClick={(e) => e.stopPropagation()}>
            <div className="st-drawer-head">
              <div style={{ minWidth: 0 }}>
                <h3 className="st-drawer-title">{selectedProject.project}</h3>
                <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                  {selectedProject.providers.join(' · ')} · {selectedProject.state_label_pt}
                </div>
              </div>
              <button className="st-icon-btn" aria-label="Fechar" onClick={() => setSelectedProjName(null)}>
                <X size={14} />
              </button>
            </div>

            <div style={{ padding: '10px 20px', background: 'var(--eq-card)', borderBottom: '1px solid var(--eq-line)' }}>
              <div className="eq-seg">
                <button className={`eq-seg-btn ${drawerTab === 'summary' ? 'active' : ''}`} onClick={() => setDrawerTab('summary')}>
                  Resumo & Bastão
                </button>
                <button className={`eq-seg-btn ${drawerTab === 'review' ? 'active' : ''}`} onClick={() => setDrawerTab('review')}>
                  Revisão 10s
                </button>
                <button className={`eq-seg-btn ${drawerTab === 'wiki' ? 'active' : ''}`} onClick={() => setDrawerTab('wiki')}>
                  Wiki ({wikiPages.length})
                </button>
                <button className={`eq-seg-btn ${drawerTab === 'codemap' ? 'active' : ''}`} onClick={() => setDrawerTab('codemap')}>
                  Símbolos
                </button>
              </div>
            </div>

            <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              {/* TAB A: RESUMO & BASTÃO */}
              {drawerTab === 'summary' && (
                <>
                  <div className="st-panel-pad">
                    <div style={{ fontSize: 15, fontWeight: 600 }}>{selectedProject.headline_pt}</div>
                    <div style={{ fontSize: 13, color: 'var(--eq-ink-2)', marginTop: 4 }}>
                      {selectedProject.status_pt}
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
                          Bastão ({selectedProject.pending_handoff.source_provider} → {selectedProject.pending_handoff.target_provider})
                        </span>
                        <button
                          className="eq-btn primary sm"
                          onClick={() => handleClaimHandoff(selectedProject.pending_handoff!.id)}
                        >
                          <Copy size={12} /> Copiar retomada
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

              {/* TAB B: REVISÃO EXECUTIVA EM 10s (DRIVER -> REVIEWER) */}
              {drawerTab === 'review' && (
                <>
                  {selectedProject.repo_path ? (
                    <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                      <button
                        className="eq-btn primary sm"
                        disabled={busyDrawer === 'rev_local'}
                        onClick={() => handleGenerateReview('local')}
                      >
                        <ShieldCheck size={13} /> {busyDrawer === 'rev_local' ? 'Revisando…' : 'Revisar diff na GPU ($0)'}
                      </button>
                      <button
                        className="eq-btn soft sm"
                        disabled={busyDrawer === 'rev_codex'}
                        onClick={() => handleGenerateReview('codex')}
                      >
                        {busyDrawer === 'rev_codex' ? 'Rodando Codex…' : 'Revisão cruzada (Codex)'}
                      </button>
                    </div>
                  ) : (
                    <div className="eq-empty">Caminho do repositório indisponível para este card.</div>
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
                            ? 'Seguro para avançar'
                            : liveReview.verdict === 'blocker'
                              ? 'Bloqueador detectado'
                              : 'Conferir riscos'}
                        </span>
                        <span className="mono" style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                          {liveReview.files_changed} arq. · +{liveReview.lines_added}/-{liveReview.lines_removed}
                        </span>
                      </div>

                      <div style={{ fontSize: 15, fontWeight: 600 }}>{liveReview.headline_pt}</div>

                      {liveReview.changes_pt.length > 0 && (
                        <div>
                          <div className="st-section-label" style={{ marginBottom: 6 }}>O que mudou</div>
                          {liveReview.changes_pt.map((c, i) => (
                            <div key={i} style={{ fontSize: 13, marginBottom: 4 }}>• {c}</div>
                          ))}
                        </div>
                      )}

                      {liveReview.risks_pt.length > 0 && (
                        <div style={{ padding: '10px 12px', borderRadius: 10, background: 'var(--eq-amber-bg)' }}>
                          <div className="st-section-label" style={{ color: 'var(--eq-amber)', marginBottom: 4 }}>
                            Pontos de atenção
                          </div>
                          {liveReview.risks_pt.map((r, i) => (
                            <div key={i} style={{ fontSize: 12.5, color: 'var(--eq-ink-1)', marginBottom: 3 }}>! {r}</div>
                          ))}
                        </div>
                      )}

                      <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
                        {liveReview.approved ? (
                          <span className="eq-pill green"><Check size={12} /> Aprovado</span>
                        ) : (
                          <button className="eq-btn primary sm" onClick={() => handleApproveReview(liveReview.id)}>
                            <Check size={12} /> Aprovar entrega
                          </button>
                        )}
                      </div>
                    </div>
                  ) : (
                    <div className="eq-empty">
                      Clique em "Revisar diff na GPU ($0)" para receber um resumo executivo de 3 bullets antes de ler qualquer diff cru.
                    </div>
                  )}
                </>
              )}

              {/* TAB C: KARPATHY LLM WIKI (.equinox/wiki/) */}
              {drawerTab === 'wiki' && (
                <>
                  <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 8 }}>
                    <span style={{ fontSize: 12.5, color: 'var(--eq-ink-2)' }}>
                      Wiki viva em <span className="mono">.equinox/wiki/</span> mantida pela GPU local para todas as IAs.
                    </span>
                    {selectedProject.repo_path && (
                      <button
                        className="eq-btn primary sm"
                        disabled={busyDrawer === 'wiki'}
                        onClick={handleCompileWiki}
                      >
                        <BookOpen size={12} /> {busyDrawer === 'wiki' ? 'Compilando…' : 'Compilar Wiki'}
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
                      Este projeto ainda não tem LLM Wiki compilada. Clique em "Compilar Wiki" para gerar `index.md`, `architecture.md`, `decisions.md`, `gotchas.md` e `log.md`.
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
                            placeholder="Buscar função, struct ou rota (ex: compute_)"
                            value={symQuery}
                            onChange={(e) => setSymQuery(e.target.value)}
                          />
                          <button className="eq-btn primary sm" type="submit" disabled={busyDrawer === 'sym'}>
                            <Search size={12} /> Buscar
                          </button>
                        </form>
                        <button className="eq-btn soft sm" onClick={handleBuildCodeMap} disabled={busyDrawer === 'map'}>
                          <Code2 size={12} /> {busyDrawer === 'map' ? '…' : 'Gerar map.md'}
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
                            Salvo em <span className="mono">{codeMap.map_path}</span> ({codeMap.files_scanned} arq. · {codeMap.symbols_indexed} símbolos · {codeMap.duration_ms}ms)
                          </div>
                          <pre className="eq-code-box" style={{ maxHeight: 320 }}>{codeMap.markdown_preview}</pre>
                        </div>
                      )}
                    </>
                  ) : (
                    <div className="eq-empty">Caminho do repositório não disponível.</div>
                  )}
                </>
              )}
            </div>
          </div>
        </div>
      )}

      {/* MODAL: Ask All AIs */}
      {askOpen && (
        <div className="st-backdrop center" onClick={() => setAskOpen(false)}>
          <div className="st-modal" role="dialog" aria-label="Perguntar às suas IAs" onClick={(e) => e.stopPropagation()}>
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">Perguntar às suas IAs</h3>
              <button className="st-icon-btn" aria-label="Fechar" onClick={() => setAskOpen(false)}>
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
                      ? 'Automático'
                      : m === 'local'
                        ? 'GPU Local'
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
                        background: msg.role === 'user' ? '#111111' : 'var(--eq-subtle)',
                        color: msg.role === 'user' ? '#ffffff' : 'var(--eq-ink-1)',
                        whiteSpace: 'pre-wrap',
                      }}
                    >
                      {msg.content}
                    </div>
                  ))}
                </div>
              )}
              <form onSubmit={handleAsk} style={{ display: 'flex', gap: 8 }}>
                <input
                  className="eq-input"
                  placeholder="Peça uma explicação, revisão ou ideia…"
                  value={askPrompt}
                  onChange={(e) => setAskPrompt(e.target.value)}
                  autoFocus
                />
                <button className="eq-btn primary" type="submit" disabled={asking}>
                  <Send size={13} /> {asking ? '…' : 'Enviar'}
                </button>
              </form>
            </div>
          </div>
        </div>
      )}

      {/* MODAL: Capture Session Handoff */}
      {handoffOpen && (
        <div className="st-backdrop center" onClick={() => setHandoffOpen(false)}>
          <div className="st-modal" role="dialog" aria-label="Passar o bastão" onClick={(e) => e.stopPropagation()}>
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">Passar o bastão para outra IA</h3>
              <button className="st-icon-btn" aria-label="Fechar" onClick={() => setHandoffOpen(false)}>
                <X size={14} />
              </button>
            </div>
            <form onSubmit={handleSaveHandoff} style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 10 }}>
              <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 8 }}>
                <input className="eq-input" placeholder="Projeto (ex: Equinox)" value={hfProj} onChange={(e) => setHfProj(e.target.value)} required />
                <input className="eq-input mono" placeholder="Pasta do repo" value={hfRepo} onChange={(e) => setHfRepo(e.target.value)} required />
              </div>
              <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 8 }}>
                <select className="eq-input" value={hfFrom} onChange={(e) => setHfFrom(e.target.value)}>
                  <option value="claude">Saindo de: Claude</option>
                  <option value="codex">Saindo de: Codex</option>
                  <option value="gemini">Saindo de: Antigravity</option>
                </select>
                <select className="eq-input" value={hfTo} onChange={(e) => setHfTo(e.target.value)}>
                  <option value="codex">Continuar em: Codex</option>
                  <option value="claude">Continuar em: Claude</option>
                  <option value="gemini">Continuar em: Antigravity</option>
                  <option value="any">Qualquer IA</option>
                </select>
              </div>
              <input className="eq-input" placeholder="Título curto do progresso" value={hfDone} onChange={(e) => setHfDone(e.target.value)} />
              <textarea className="eq-textarea" placeholder="Próximo passo exato para a outra IA" value={hfNext} onChange={(e) => setHfNext(e.target.value)} />
              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                <button type="button" className="eq-btn soft" onClick={() => setHandoffOpen(false)}>Cancelar</button>
                <button type="submit" className="eq-btn primary" disabled={savingHf}>
                  <Check size={13} /> {savingHf ? 'Salvando…' : 'Salvar bastão'}
                </button>
              </div>
            </form>
          </div>
        </div>
      )}
    </div>
  );
}
