import { useEffect, useState } from 'react';
import {
  ArrowRight,
  Check,
  ChevronRight,
  Cpu,
  MessageSquare,
  Send,
  ShieldAlert,
  Sparkles,
  X,
} from 'lucide-react';
import {
  api,
  AttentionRadar,
  ChatMessage,
  fmtModelName,
  fmtTime,
  fmtTokens,
  GatewayOverview,
  OverviewPayload,
  QuotaRadarReport,
  SessionHandoff,
  SetupStatus,
  WorkOrder,
  WorkOrderStep,
} from '../api';

interface Props {
  overview: OverviewPayload;
  setup: SetupStatus;
  refreshTick: number;
  onNavigate: (tab: 'now' | 'flow' | 'health') => void;
  onOpenSettings: (section?: 'connections' | 'local' | 'memory' | 'rules' | 'remote') => void;
  onOpenHealthDrawer: (drawer: 'gateway' | 'filter' | 'waterfall' | 'kaizen' | 'report') => void;
  onRefresh: () => void;
  onToast: (msg: string) => void;
}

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
  const [quota, setQuota] = useState<QuotaRadarReport | null>(null);
  const [radar, setRadar] = useState<AttentionRadar | null>(null);
  const [gateway, setGateway] = useState<GatewayOverview | null>(null);
  const [handoffs, setHandoffs] = useState<SessionHandoff[]>([]);

  // Progressive disclosure modals & drawers (ZERO forms exposed on main canvas!)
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

  const [selectedWo, setSelectedWo] = useState<{
    wo: WorkOrder;
    steps: WorkOrderStep[];
  } | null>(null);
  const [auditing, setAuditing] = useState(false);

  useEffect(() => {
    api.quotaRadar().then(setQuota).catch(() => {});
    api.attentionRadar().then(setRadar).catch(() => {});
    api.mcpGateway().then(setGateway).catch(() => {});
    api.handoffsList().then((r) => setHandoffs(r.items.filter((h) => h.status !== 'completed'))).catch(() => {});
  }, [refreshTick]);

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
      onToast(err instanceof Error ? err.message : 'Erro ao salvar handoff.');
    } finally {
      setSavingHf(false);
    }
  }

  async function handleClaimHandoff(id: string) {
    try {
      const res = await api.handoffClaim(id, 'dashboard');
      await navigator.clipboard?.writeText(res.markdown).catch(() => {});
      onToast('Prompt de retomada copiado para a área de transferência.');
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao retomar handoff.');
    }
  }

  async function openWorkOrder(id: string) {
    try {
      const d = await api.workOrderGet(id);
      setSelectedWo({ wo: d.work_order, steps: d.steps });
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao abrir tarefa.');
    }
  }

  async function handleAuditWo() {
    if (!selectedWo) return;
    setAuditing(true);
    try {
      await api.workOrderAudit(selectedWo.wo.id);
      const refreshed = await api.workOrderGet(selectedWo.wo.id);
      setSelectedWo({ wo: refreshed.work_order, steps: refreshed.steps });
      onToast('Auditoria do diff concluída.');
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao auditar diff.');
    } finally {
      setAuditing(false);
    }
  }

  const localReady = setup.local_ready || overview.engine.status === 'ready';
  const attentionCount = radar?.needs_attention_count ?? 0;
  const workingCount = radar?.working_count ?? 0;
  const collisions = radar?.collisions ?? [];
  const headline =
    collisions.length > 0
      ? `Conflito potencial em ${collisions[0].project}`
      : attentionCount > 0
        ? `${attentionCount} agente${attentionCount > 1 ? 's' : ''} aguardando você`
        : workingCount > 0
          ? `${workingCount} agente${workingCount > 1 ? 's' : ''} em andamento`
          : 'Tudo sob controle';

  const subtitle =
    quota?.advice_pt ||
    'Suas IAs compartilhando memória, economizando cota e usando a GPU local quando vale a pena.';

  const findQuota = (p: string) => quota?.items.find((i) => i.provider === p);
  const claudeQ = findQuota('claude');
  const codexQ = findQuota('codex');
  const geminiQ = findQuota('gemini');

  const engines = [
    {
      id: 'claude',
      name: 'Claude',
      connected: setup.claude_connected,
      pct: claudeQ?.usage_pct ?? 0,
      color: 'var(--eq-claude)',
      right: claudeQ
        ? claudeQ.eta_minutes_to_limit !== null
          ? `~${Math.round(claudeQ.eta_minutes_to_limit / 60)}h livre`
          : 'Leve'
        : setup.claude_connected
          ? 'Conectado'
          : 'Conectar',
      footLeft: claudeQ ? `${fmtTokens(claudeQ.five_hour_tokens)} / 5h` : 'Bloco 5h',
      footRight: `${Math.round(claudeQ?.usage_pct ?? 0)}%`,
    },
    {
      id: 'codex',
      name: 'Codex',
      connected: setup.codex_connected,
      pct: codexQ?.usage_pct ?? 0,
      color: 'var(--eq-codex)',
      right: codexQ
        ? codexQ.eta_minutes_to_limit !== null
          ? `~${Math.round(codexQ.eta_minutes_to_limit / 60)}h livre`
          : 'Leve'
        : setup.codex_connected
          ? 'Conectado'
          : 'Conectar',
      footLeft: codexQ ? `${fmtTokens(codexQ.five_hour_tokens)} / 5h` : 'Bloco 5h',
      footRight: `${Math.round(codexQ?.usage_pct ?? 0)}%`,
    },
    {
      id: 'gemini',
      name: 'Antigravity',
      connected: setup.gemini_connected,
      pct: geminiQ?.usage_pct ?? 0,
      color: 'var(--eq-gemini)',
      right: geminiQ
        ? geminiQ.eta_minutes_to_limit !== null
          ? `~${Math.round(geminiQ.eta_minutes_to_limit / 60)}h livre`
          : 'Leve'
        : setup.gemini_connected
          ? 'Conectado'
          : 'Conectar',
      footLeft: geminiQ ? `${fmtTokens(geminiQ.five_hour_tokens)} / 5h` : 'Bloco 5h',
      footRight: `${Math.round(geminiQ?.usage_pct ?? 0)}%`,
    },
    {
      id: 'local',
      name: 'GPU Local',
      connected: localReady,
      pct: overview.queue
        ? Math.min(100, Math.round(((overview.queue.ram_total_mb - overview.queue.ram_free_mb) / Math.max(1, overview.queue.ram_total_mb)) * 100))
        : 0,
      color: 'var(--eq-local)',
      right: localReady ? 'Custo $0' : 'Em espera',
      footLeft: fmtModelName(overview.engine.active_model || setup.active_local_model),
      footRight: overview.queue ? `${overview.queue.running_count} rodando` : 'Livre',
    },
  ];

  const showGatewaySpotlight =
    gateway && gateway.potential_additional_savings >= 4000;

  return (
    <div>
      {/* 1. Editorial Hero */}
      <div className="st-page-head">
        <div>
          <h1 className="st-h1">{headline}</h1>
          <p className="st-sub">{subtitle}</p>
        </div>
        <div className="st-hero-stat">
          <div className="st-hero-num">{fmtTokens(overview.stats.frontier_tokens_saved)}</div>
          <div className="st-hero-lbl">tokens economizados</div>
        </div>
      </div>

      {/* 2. Unified 4-Engine Live Pulse Strip */}
      <div className="st-strip">
        {engines.map((eng) => (
          <div
            key={eng.id}
            className="st-strip-cell"
            onClick={() => onOpenSettings(eng.id === 'local' ? 'local' : 'connections')}
          >
            <div className="st-cell-top">
              <span className="st-cell-name">
                <span className={`eq-dot ${eng.connected ? 'green' : 'gray'}`} />
                {eng.name}
              </span>
              <span className="st-cell-meta">{eng.right}</span>
            </div>
            <div className="st-track">
              <div
                className="st-track-fill"
                style={{
                  width: `${Math.max(eng.connected ? 3 : 0, Math.min(100, eng.pct))}%`,
                  background: eng.pct >= 80 ? 'var(--eq-red)' : eng.color,
                }}
              />
            </div>
            <div className="st-cell-foot">
              <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', maxWidth: 135 }}>
                {eng.footLeft}
              </span>
              <span>{eng.footRight}</span>
            </div>
          </div>
        ))}
      </div>

      {/* 3. Single High-Impact Spotlight Opportunity */}
      {showGatewaySpotlight && (
        <div className="st-spotlight">
          <div>
            <div className="st-spotlight-title">
              Suas IAs carregam {gateway.total_servers} ferramentas no início de cada conversa
            </div>
            <div className="st-spotlight-sub">
              Ative o modo leve para recuperar ~{fmtTokens(gateway.potential_additional_savings)} tokens por turno (com backup automático).
            </div>
          </div>
          <button
            className="eq-btn light sm"
            onClick={() => {
              onNavigate('health');
              onOpenHealthDrawer('gateway');
            }}
          >
            Revisar e ativar <ArrowRight size={13} />
          </button>
        </div>
      )}

      {/* 4. Attention & Live Sessions (Zero exposed forms — clean popovers on demand!) */}
      <section className="st-section">
        <div className="st-section-head">
          <span className="st-section-label">Agora nas suas sessões</span>
          <div style={{ display: 'flex', gap: 6 }}>
            <button className="eq-btn soft sm" onClick={() => setHandoffOpen(true)}>
              + Passar bastão
            </button>
            <button className="eq-btn primary sm" onClick={openAskModal}>
              <MessageSquare size={12} /> Perguntar às IAs
            </button>
          </div>
        </div>

        <div className="st-panel">
          {collisions.map((col) => (
            <div key={col.repo_path} className="st-row" style={{ background: 'var(--eq-amber-bg)' }}>
              <div className="st-row-left">
                <div className="st-row-icon" style={{ background: '#ffffff', color: 'var(--eq-amber)' }}>
                  <ShieldAlert size={16} />
                </div>
                <div style={{ minWidth: 0 }}>
                  <div className="st-row-title">
                    {col.providers.length > 1
                      ? `${col.providers.join(' e ')} mexendo juntas em ${col.project}`
                      : `${col.session_count} sessões de ${col.providers[0] ?? 'IA'} mexendo juntas em ${col.project}`}
                  </div>
                  <div className="st-row-sub">
                    Reserve arquivos em Fluxo para evitar sobrescrita ({col.dirty_files_preview.slice(0, 3).join(', ') || 'alterações abertas'}).
                  </div>
                </div>
              </div>
              <button className="eq-btn soft sm" onClick={() => onNavigate('flow')}>
                Proteger
              </button>
            </div>
          ))}

          {handoffs.slice(0, 3).map((hf) => (
            <div key={hf.id} className="st-row">
              <div className="st-row-left">
                <div className="st-row-icon">
                  <Sparkles size={15} />
                </div>
                <div style={{ minWidth: 0 }}>
                  <div className="st-row-title">
                    Bastão pronto · {hf.project} ({hf.source_provider} → {hf.target_provider})
                  </div>
                  <div className="st-row-sub st-clamp-2">{hf.pending_next_steps}</div>
                </div>
              </div>
              <div className="st-row-right">
                <button className="eq-btn soft sm" onClick={() => handleClaimHandoff(hf.id)}>
                  Copiar retomada
                </button>
              </div>
            </div>
          ))}

          {radar && radar.agents.length > 0 ? (
            radar.agents.slice(0, 5).map((ag) => (
              <div key={ag.id} className="st-row">
                <div className="st-row-left">
                  <span
                    className={`eq-dot ${
                      ag.state === 'needs_attention'
                        ? 'red'
                        : ag.state === 'working'
                          ? 'blue'
                          : 'green'
                    }`}
                  />
                  <div style={{ minWidth: 0 }}>
                    <div className="st-row-title">
                      {ag.project}{' '}
                      <span style={{ color: 'var(--eq-ink-3)', fontWeight: 400 }}>
                        · {ag.provider}
                      </span>
                    </div>
                    <div className="st-row-sub" style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                      {ag.state_reason || ag.title}
                    </div>
                  </div>
                </div>
                <div className="st-row-right">
                  {ag.obese && <span className="eq-pill amber">Conversa pesada</span>}
                  <span
                    className={`eq-pill ${
                      ag.state === 'needs_attention'
                        ? 'red'
                        : ag.state === 'working'
                          ? 'blue'
                          : 'gray'
                    }`}
                  >
                    {ag.state === 'needs_attention'
                      ? 'Precisa de você'
                      : ag.state === 'working'
                        ? 'Rodando'
                        : 'Pronto'}
                  </span>
                </div>
              </div>
            ))
          ) : (
            collisions.length === 0 &&
            handoffs.length === 0 && (
              <div className="st-row">
                <div className="st-row-left">
                  <span className="eq-dot green" />
                  <div>
                    <div className="st-row-title">Nenhuma sessão aguardando você</div>
                    <div className="st-row-sub">
                      Abra Claude, Codex ou Antigravity normalmente — o Equinox coordena tudo em silêncio.
                    </div>
                  </div>
                </div>
                <button className="eq-btn soft sm" onClick={() => onNavigate('flow')}>
                  Criar missão
                </button>
              </div>
            )
          )}
        </div>
      </section>

      {/* 5. Recent Delegated Deliveries (Click row -> Slide-Over Diff Drawer!) */}
      <section className="st-section">
        <div className="st-section-head">
          <span className="st-section-label">Entregas recentes</span>
          <button className="eq-btn ghost sm" onClick={() => onNavigate('flow')}>
            Ver todas <ChevronRight size={13} />
          </button>
        </div>

        <div className="st-panel">
          {overview.recent_work_orders.length === 0 ? (
            <div className="eq-empty" style={{ padding: '24px 16px' }}>
              Ainda sem tarefas delegadas. Quando suas IAs enviarem micro-fatias para a GPU local, o histórico aparece aqui.
            </div>
          ) : (
            overview.recent_work_orders.slice(0, 6).map((wo) => (
              <div
                key={wo.id}
                className="st-row clickable"
                onClick={() => openWorkOrder(wo.id)}
              >
                <div className="st-row-left">
                  <div className="st-row-icon">
                    <Cpu size={14} />
                  </div>
                  <div style={{ minWidth: 0 }}>
                    <div
                      className="st-row-title"
                      style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}
                    >
                      {wo.title}
                    </div>
                    <div className="st-row-sub">
                      {wo.assigned_engine === 'local' ? 'GPU Local' : wo.assigned_engine} ·{' '}
                      {fmtTime(wo.created_at)}
                      {wo.frontier_tokens_saved > 0
                        ? ` · poupou ~${fmtTokens(wo.frontier_tokens_saved)} tok`
                        : ''}
                    </div>
                  </div>
                </div>
                <div className="st-row-right">
                  <span
                    className={`eq-pill ${
                      wo.status === 'succeeded' || wo.status === 'applied'
                        ? 'green'
                        : wo.status === 'running' || wo.status === 'queued'
                          ? 'blue'
                          : 'gray'
                    }`}
                  >
                    {wo.status === 'succeeded' || wo.status === 'applied'
                      ? 'Concluída'
                      : wo.status === 'running'
                        ? 'Rodando'
                        : wo.status === 'queued'
                          ? 'Na fila'
                          : 'Interrompida'}
                  </span>
                  <ChevronRight size={14} color="var(--eq-ink-4)" />
                </div>
              </div>
            ))
          )}
        </div>
      </section>

      {/* MODAL: Ask All AIs */}
      {askOpen && (
        <div className="st-backdrop center" onClick={() => setAskOpen(false)}>
          <div className="st-modal" onClick={(e) => e.stopPropagation()}>
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">Perguntar às suas IAs</h3>
              <button className="st-icon-btn" onClick={() => setAskOpen(false)}>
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
                <div
                  style={{
                    maxHeight: 260,
                    overflowY: 'auto',
                    display: 'flex',
                    flexDirection: 'column',
                    gap: 8,
                    padding: '4px 0',
                  }}
                >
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
          <div className="st-modal" onClick={(e) => e.stopPropagation()}>
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">Passar o bastão para outra IA</h3>
              <button className="st-icon-btn" onClick={() => setHandoffOpen(false)}>
                <X size={14} />
              </button>
            </div>
            <form onSubmit={handleSaveHandoff} style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 10 }}>
              <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 8 }}>
                <input
                  className="eq-input"
                  placeholder="Projeto (ex: Equinox)"
                  value={hfProj}
                  onChange={(e) => setHfProj(e.target.value)}
                  required
                />
                <input
                  className="eq-input mono"
                  placeholder="Pasta do repo"
                  value={hfRepo}
                  onChange={(e) => setHfRepo(e.target.value)}
                  required
                />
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
              <textarea
                className="eq-textarea"
                placeholder="O que já foi concluído?"
                value={hfDone}
                onChange={(e) => setHfDone(e.target.value)}
              />
              <input
                className="eq-input"
                placeholder="Próximo passo exato para a outra IA"
                value={hfNext}
                onChange={(e) => setHfNext(e.target.value)}
              />
              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
                <button type="button" className="eq-btn soft" onClick={() => setHandoffOpen(false)}>
                  Cancelar
                </button>
                <button type="submit" className="eq-btn primary" disabled={savingHf}>
                  <Check size={13} /> {savingHf ? 'Salvando…' : 'Salvar bastão'}
                </button>
              </div>
            </form>
          </div>
        </div>
      )}

      {/* SLIDE-OVER DRAWER: Work Order Diff & Audit */}
      {selectedWo && (
        <div className="st-backdrop" onClick={() => setSelectedWo(null)}>
          <div className="st-drawer" onClick={(e) => e.stopPropagation()}>
            <div className="st-drawer-head">
              <div style={{ minWidth: 0 }}>
                <h3 className="st-drawer-title" style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                  {selectedWo.wo.title}
                </h3>
                <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                  {selectedWo.wo.assigned_engine} · {selectedWo.wo.status} · {selectedWo.wo.steps_taken} passos
                </div>
              </div>
              <button className="st-icon-btn" onClick={() => setSelectedWo(null)}>
                <X size={14} />
              </button>
            </div>
            <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              {selectedWo.wo.error && (
                <div
                  style={{
                    padding: '11px 13px',
                    borderRadius: 10,
                    background: 'var(--eq-red-bg)',
                    color: 'var(--eq-red)',
                    fontSize: 13,
                  }}
                >
                  {selectedWo.wo.error}
                </div>
              )}

              {selectedWo.wo.summary && (
                <div className="st-panel-pad">
                  <div className="st-section-label" style={{ marginBottom: 6 }}>Resumo</div>
                  <div style={{ fontSize: 13.5, whiteSpace: 'pre-wrap' }}>{selectedWo.wo.summary}</div>
                </div>
              )}

              <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                {selectedWo.wo.git_diff && (
                  <button className="eq-btn soft sm" onClick={handleAuditWo} disabled={auditing}>
                    {auditing ? 'Auditando…' : 'Auditar diff na GPU'}
                  </button>
                )}
                {selectedWo.wo.worktree_path && selectedWo.wo.status === 'succeeded' && (
                  <button
                    className="eq-btn primary sm"
                    onClick={async () => {
                      await api.workOrderApply(selectedWo.wo.id);
                      onToast('Alterações aplicadas ao repositório.');
                      setSelectedWo(null);
                      onRefresh();
                    }}
                  >
                    Aplicar no repositório
                  </button>
                )}
              </div>

              {selectedWo.wo.audit_report && (
                <div className="st-panel-pad">
                  <div className="st-section-label" style={{ marginBottom: 6 }}>Auditoria</div>
                  <pre className="eq-code-box">{selectedWo.wo.audit_report}</pre>
                </div>
              )}

              {selectedWo.wo.git_diff && (
                <div>
                  <div className="st-section-label" style={{ marginBottom: 6 }}>Alterações (Diff)</div>
                  <pre className="eq-code-box">{selectedWo.wo.git_diff}</pre>
                </div>
              )}
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
