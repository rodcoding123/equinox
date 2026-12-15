import { useEffect, useState } from 'react';
import {
  CheckCircle2,
  Cpu,
  Flame,
  Inbox,
  Lock,
  Play,
  Plus,
  Send,
  Sparkles,
  Trash2,
  Unlock,
} from 'lucide-react';
import {
  OrchestratorOverview,
  api,
  fmtTime,
} from '../api';

interface Props {
  refreshTick: number;
  onRefresh: () => void;
  onToast: (msg: string) => void;
}

export function OrchestratorPanel({ refreshTick, onRefresh, onToast }: Props) {
  const [data, setData] = useState<OrchestratorOverview | null>(null);
  const [busy, setBusy] = useState<string | null>(null);

  // Plan Mission DAG form
  const [showPlan, setShowPlan] = useState(false);
  const [mTitle, setMTitle] = useState('');
  const [mRepo, setMRepo] = useState('');
  const [mObj, setMObj] = useState('');

  // Quick File Lease form
  const [lRepo, setLRepo] = useState('');
  const [lFiles, setLFiles] = useState('');
  const [lProvider, setLProvider] = useState('claude');
  const [lReason, setLReason] = useState('');

  // Quick Agent Inbox Message form
  const [msgFrom, setMsgFrom] = useState('claude');
  const [msgTo, setMsgTo] = useState('codex');
  const [msgProj, setMsgProj] = useState('');
  const [msgSubj, setMsgSubj] = useState('');
  const [msgBody, setMsgBody] = useState('');

  async function load() {
    try {
      const ov = await api.orchestratorOverview();
      setData(ov);
    } catch {
      // transient
    }
  }

  useEffect(() => {
    load();
  }, [refreshTick]);

  async function handlePlanMission(e: React.FormEvent) {
    e.preventDefault();
    if (!mTitle.trim() || !mRepo.trim() || !mObj.trim()) return;
    setBusy('plan');
    try {
      const res = await api.orchestratorMissionPlan({
        title: mTitle.trim(),
        repo_path: mRepo.trim(),
        objective: mObj.trim(),
      });
      setMTitle('');
      setMObj('');
      setShowPlan(false);
      onToast(`Missão "${res.mission.title}" decomposta em ${res.nodes.length} beads!`);
      await load();
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao planejar missão.');
    } finally {
      setBusy(null);
    }
  }

  async function handleDispatchWave(id: string) {
    setBusy(`wave-${id}`);
    try {
      const res = await api.orchestratorMissionDispatch(id);
      onToast(
        res.dispatched.length > 0
          ? `${res.dispatched.length} bead(s) prontos despachados!`
          : 'Nenhum bead pronto no momento (aguardando dependências).'
      );
      await load();
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Falha ao despachar onda.');
    } finally {
      setBusy(null);
    }
  }

  async function handleDeleteMission(id: string) {
    setBusy(`del-${id}`);
    try {
      await api.orchestratorMissionDelete(id);
      onToast('Missão removida.');
      await load();
    } finally {
      setBusy(null);
    }
  }

  async function handleCreateLease(e: React.FormEvent) {
    e.preventDefault();
    const files = lFiles
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean);
    if (!lRepo.trim() || files.length === 0) return;
    setBusy('lease');
    try {
      const res = await api.orchestratorLeaseAcquire({
        repo_path: lRepo.trim(),
        files,
        holder_provider: lProvider,
        reason: lReason.trim() || undefined,
        ttl_mins: 20,
      });
      if (res.conflicts.length > 0) {
        onToast(
          `Conflito! ${res.conflicts[0].requested_file} já reservado por ${res.conflicts[0].held_by_provider}.`
        );
      } else {
        onToast(`${res.acquired.length} arquivo(s) reservados para ${lProvider}.`);
        setLFiles('');
        setLReason('');
      }
      await load();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao reservar arquivos.');
    } finally {
      setBusy(null);
    }
  }

  async function handleReleaseLease(id: string) {
    await api.orchestratorLeaseRelease(id);
    onToast('Reserva liberada.');
    await load();
  }

  async function handleSendMessage(e: React.FormEvent) {
    e.preventDefault();
    if (!msgSubj.trim() || !msgBody.trim()) return;
    setBusy('msg');
    try {
      await api.orchestratorMessageSend({
        from_provider: msgFrom,
        to_provider: msgTo,
        project: msgProj.trim() || 'global',
        subject: msgSubj.trim(),
        body: msgBody.trim(),
      });
      setMsgSubj('');
      setMsgBody('');
      onToast(`Mensagem enviada (${msgFrom} → ${msgTo}).`);
      await load();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao enviar mensagem.');
    } finally {
      setBusy(null);
    }
  }

  async function handleAckMessage(id: string) {
    await api.orchestratorMessageAck(id);
    await load();
  }

  if (!data) {
    return <div className="eq-empty">Carregando Orquestrador Multi-Agente…</div>;
  }

  return (
    <div>
      {/* 1. Mission DAG Board (Beads / Vibe Kanban) */}
      <section className="eq-card">
        <div className="eq-card-head">
          <div>
            <h2 className="eq-section-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
              <Cpu size={17} /> Quadro de Missões & Beads (DAG Multi-IA)
            </h2>
            <p className="eq-section-desc">
              Quebre entregas em micro-tarefas encadeadas com dependências explícitas e despache cada etapa pro motor ideal (GPU Local, Codex, Claude ou Gemini).
            </p>
          </div>
          <button className="eq-btn primary sm" onClick={() => setShowPlan((v) => !v)}>
            <Plus size={14} /> Nova Missão (DAG)
          </button>
        </div>

        {showPlan && (
          <form
            onSubmit={handlePlanMission}
            style={{
              background: 'var(--eq-subtle)',
              borderRadius: 'var(--eq-r-md)',
              padding: 16,
              marginBottom: 16,
            }}
          >
            <div className="eq-grid-2">
              <div className="eq-field">
                <label className="eq-label">Título da missão</label>
                <input
                  className="eq-input"
                  placeholder="Ex: Migrar módulo de faturas para PostgreSQL"
                  value={mTitle}
                  onChange={(e) => setMTitle(e.target.value)}
                  required
                />
              </div>
              <div className="eq-field">
                <label className="eq-label">Pasta do repositório</label>
                <input
                  className="eq-input mono"
                  placeholder="Ex: D:\Dev\meu-projeto"
                  value={mRepo}
                  onChange={(e) => setMRepo(e.target.value)}
                  required
                />
              </div>
            </div>
            <div className="eq-field">
              <label className="eq-label">Objetivo (a GPU local decompõe em 3–5 beads com dependências)</label>
              <textarea
                className="eq-textarea"
                rows={3}
                placeholder="Descreva o que precisa ser construído e verificado..."
                value={mObj}
                onChange={(e) => setMObj(e.target.value)}
                required
              />
            </div>
            <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
              <button type="button" className="eq-btn soft sm" onClick={() => setShowPlan(false)}>
                Cancelar
              </button>
              <button type="submit" className="eq-btn primary sm" disabled={busy === 'plan'}>
                <Sparkles size={13} />
                {busy === 'plan' ? 'Decompondo em Beads…' : 'Decompor em Beads (GPU grátis)'}
              </button>
            </div>
          </form>
        )}

        {data.missions.length === 0 ? (
          <div className="eq-empty" style={{ padding: '20px 12px' }}>
            Nenhuma missão DAG ativa ainda. Clique em &quot;Nova Missão (DAG)&quot; para orquestrar etapas entre GPU Local, Codex, Claude e Gemini.
          </div>
        ) : (
          <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
            {data.missions.map((m) => (
              <div
                key={m.mission.id}
                style={{
                  border: '1px solid var(--eq-line-strong)',
                  borderRadius: 'var(--eq-r-md)',
                  padding: '15px 17px',
                  background: '#fafafa',
                }}
              >
                <div className="eq-card-head" style={{ marginBottom: 10 }}>
                  <div>
                    <div className="eq-row-name" style={{ fontSize: 15 }}>
                      {m.mission.title}
                      <span
                        className={`eq-pill ${m.mission.status === 'done' ? 'green' : 'blue'}`}
                        style={{ marginLeft: 8 }}
                      >
                        {m.done_count}/{m.nodes.length} ({m.progress_pct.toFixed(0)}%)
                      </span>
                    </div>
                    <div className="eq-row-hint mono" style={{ fontSize: 12 }}>
                      {m.mission.repo_path}
                    </div>
                  </div>
                  <div style={{ display: 'flex', gap: 6 }}>
                    {m.ready_count > 0 && (
                      <button
                        className="eq-btn primary sm"
                        disabled={busy === `wave-${m.mission.id}`}
                        onClick={() => handleDispatchWave(m.mission.id)}
                      >
                        <Play size={13} />
                        {busy === `wave-${m.mission.id}`
                          ? 'Despachando…'
                          : `Executar Onda (${m.ready_count} prontos)`}
                      </button>
                    )}
                    <button
                      className="eq-btn danger sm"
                      disabled={busy === `del-${m.mission.id}`}
                      onClick={() => handleDeleteMission(m.mission.id)}
                      title="Excluir missão"
                    >
                      <Trash2 size={13} />
                    </button>
                  </div>
                </div>

                <div
                  style={{
                    display: 'grid',
                    gridTemplateColumns: 'repeat(auto-fit, minmax(220px, 1fr))',
                    gap: 10,
                  }}
                >
                  {m.nodes.map((n, idx) => {
                    const stCls =
                      n.status === 'done'
                        ? 'green'
                        : n.status === 'running'
                          ? 'amber'
                          : n.status === 'failed'
                            ? 'red'
                            : n.status === 'ready'
                              ? 'blue'
                              : 'gray';
                    return (
                      <div
                        key={n.id}
                        style={{
                          background: 'var(--eq-card)',
                          borderRadius: 12,
                          padding: '11px 13px',
                          border: '1px solid var(--eq-line)',
                        }}
                      >
                        <div style={{ display: 'flex', justifyContent: 'space-between', gap: 6, marginBottom: 4 }}>
                          <strong style={{ fontSize: 13 }}>
                            #{idx + 1} {n.title}
                          </strong>
                          <span className={`eq-pill ${stCls}`} style={{ padding: '2px 7px', fontSize: 11 }}>
                            {humanNodeStatus(n.status)}
                          </span>
                        </div>
                        <div style={{ fontSize: 12, color: 'var(--eq-ink-2)', marginBottom: 6 }}>
                          {n.spec.length > 110 ? `${n.spec.slice(0, 110)}…` : n.spec}
                        </div>
                        <div style={{ display: 'flex', gap: 5, flexWrap: 'wrap' }}>
                          <span className="eq-pill gray" style={{ padding: '1px 7px', fontSize: 11 }}>
                            motor: {n.assigned_engine}
                          </span>
                          {n.depends_on.length > 0 && (
                            <span className="eq-pill amber" style={{ padding: '1px 7px', fontSize: 11 }}>
                              depende de {n.depends_on.length} etapa(s)
                            </span>
                          )}
                        </div>
                      </div>
                    );
                  })}
                </div>
              </div>
            ))}
          </div>
        )}
      </section>

      {/* 2. File Leases + Async Agent Inbox (MCP Agent Mail) */}
      <div className="eq-grid-2">
        <section className="eq-card">
          <div className="eq-card-head">
            <div>
              <h2 className="eq-section-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                <Lock size={16} /> Reservas de Arquivo (File Leases)
              </h2>
              <p className="eq-section-desc">
                Evita sobrescritas quando Claude, Codex e Antigravity trabalham no mesmo repo (via <code>equinox_lease_files</code>).
              </p>
            </div>
            <span className="eq-pill blue">{data.leases.length} ativas</span>
          </div>

          <form onSubmit={handleCreateLease} style={{ marginBottom: 14 }}>
            <div style={{ display: 'grid', gridTemplateColumns: '1fr 110px', gap: 8, marginBottom: 8 }}>
              <input
                className="eq-input mono"
                placeholder="Repo (ex: D:\Dev\Equinox)"
                value={lRepo}
                onChange={(e) => setLRepo(e.target.value)}
                required
              />
              <select
                className="eq-input"
                value={lProvider}
                onChange={(e) => setLProvider(e.target.value)}
              >
                <option value="claude">Claude</option>
                <option value="codex">Codex</option>
                <option value="gemini">Gemini</option>
                <option value="local">Local</option>
              </select>
            </div>
            <div style={{ display: 'flex', gap: 8 }}>
              <input
                className="eq-input mono"
                placeholder="Arquivos separados por vírgula (ex: src/api.rs, web/src/App.tsx)"
                value={lFiles}
                onChange={(e) => setLFiles(e.target.value)}
                required
              />
              <button type="submit" className="eq-btn soft sm" disabled={busy === 'lease'}>
                Reservar
              </button>
            </div>
          </form>

          {data.leases.length === 0 ? (
            <div className="eq-empty" style={{ padding: '16px 8px' }}>
              Nenhum arquivo reservado no momento.
            </div>
          ) : (
            <div className="eq-settings-group">
              {data.leases.map((l) => (
                <div key={l.id} className="eq-settings-row">
                  <div style={{ minWidth: 0 }}>
                    <div className="eq-row-name mono" style={{ fontSize: 12.5 }}>
                      {l.file_pattern}{' '}
                      <span className="eq-pill amber" style={{ marginLeft: 6 }}>
                        {l.holder_provider}
                      </span>
                    </div>
                    <div className="eq-row-hint">
                      {l.repo_path} · expira {fmtTime(l.expires_at)}
                      {l.reason ? ` · ${l.reason}` : ''}
                    </div>
                  </div>
                  <button
                    className="eq-btn soft sm"
                    onClick={() => handleReleaseLease(l.id)}
                    title="Liberar reserva"
                  >
                    <Unlock size={13} />
                  </button>
                </div>
              ))}
            </div>
          )}
        </section>

        <section className="eq-card">
          <div className="eq-card-head">
            <div>
              <h2 className="eq-section-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                <Inbox size={16} /> Inbox entre IAs (Agent Mail)
              </h2>
              <p className="eq-section-desc">
                Recados assíncronos entre Claude, Codex e Gemini injetados automaticamente no <code>equinox_get_context</code>.
              </p>
            </div>
            <span className="eq-pill gray">{data.messages.length} msgs</span>
          </div>

          <form onSubmit={handleSendMessage} style={{ marginBottom: 14 }}>
            <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 8, marginBottom: 8 }}>
              <select className="eq-input" value={msgFrom} onChange={(e) => setMsgFrom(e.target.value)}>
                <option value="claude">De: Claude</option>
                <option value="codex">De: Codex</option>
                <option value="gemini">De: Gemini</option>
                <option value="user">De: Você</option>
              </select>
              <select className="eq-input" value={msgTo} onChange={(e) => setMsgTo(e.target.value)}>
                <option value="codex">Para: Codex</option>
                <option value="claude">Para: Claude</option>
                <option value="gemini">Para: Gemini</option>
                <option value="all">Para: Todas</option>
              </select>
            </div>
            <div style={{ display: 'grid', gridTemplateColumns: '110px 1fr', gap: 8, marginBottom: 8 }}>
              <input
                className="eq-input"
                placeholder="Projeto"
                value={msgProj}
                onChange={(e) => setMsgProj(e.target.value)}
              />
              <input
                className="eq-input"
                placeholder="Assunto (ex: Endpoint /api/billing pronto)"
                value={msgSubj}
                onChange={(e) => setMsgSubj(e.target.value)}
                required
              />
            </div>
            <div style={{ display: 'flex', gap: 8 }}>
              <input
                className="eq-input"
                placeholder="Instrução / schema / próximo passo para a outra IA..."
                value={msgBody}
                onChange={(e) => setMsgBody(e.target.value)}
                required
              />
              <button type="submit" className="eq-btn primary sm" disabled={busy === 'msg'}>
                <Send size={13} /> Enviar
              </button>
            </div>
          </form>

          {data.messages.length === 0 ? (
            <div className="eq-empty" style={{ padding: '16px 8px' }}>
              Nenhuma mensagem no Inbox ainda.
            </div>
          ) : (
            <div className="eq-settings-group">
              {data.messages.slice(0, 8).map((m) => (
                <div key={m.id} className="eq-settings-row">
                  <div style={{ minWidth: 0 }}>
                    <div className="eq-row-name" style={{ fontSize: 13 }}>
                      {m.subject}{' '}
                      <span className="eq-pill blue" style={{ marginLeft: 6, fontSize: 11 }}>
                        {m.from_provider} → {m.to_provider}
                      </span>
                      {m.status === 'unread' && (
                        <span className="eq-pill amber" style={{ marginLeft: 5, fontSize: 11 }}>
                          não lida
                        </span>
                      )}
                    </div>
                    <div className="eq-row-hint">
                      {m.body} · {fmtTime(m.created_at)}
                    </div>
                  </div>
                  {m.status === 'unread' && (
                    <button
                      className="eq-btn soft sm"
                      onClick={() => handleAckMessage(m.id)}
                      title="Marcar como lida"
                    >
                      <CheckCircle2 size={13} />
                    </button>
                  )}
                </div>
              ))}
            </div>
          )}
        </section>
      </div>
    </div>
  );
}

function humanNodeStatus(s: string): string {
  switch (s) {
    case 'blocked':
      return 'Bloqueada';
    case 'ready':
      return 'Pronta';
    case 'running':
      return 'Rodando';
    case 'done':
      return 'Concluída';
    case 'failed':
      return 'Falhou';
    default:
      return s;
  }
}

export { Flame };
