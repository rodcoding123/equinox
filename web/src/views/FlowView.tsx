import { useEffect, useMemo, useState } from 'react';
import {
  Check,
  FileText,
  Layers,
  Lock,
  Mail,
  Play,
  Plus,
  Sparkles,
  Trash2,
  X,
} from 'lucide-react';
import {
  api,
  fmtCronHuman,
  fmtTime,
  fmtTokens,
  MissionNode,
  MissionTemplate,
  MissionWithNodes,
  OrchestratorOverview,
  ProjectNote,
  ScheduledTask,
  WorkOrder,
} from '../api';
import { fetchCached, getCached } from '../cache';

interface Props {
  refreshTick: number;
  onRefresh: () => void;
  onToast: (msg: string) => void;
}

const ENGINE_META: Record<string, { label: string; color: string }> = {
  claude: { label: 'Claude', color: '#c25e2c' },
  codex: { label: 'Codex', color: '#111111' },
  gemini: { label: 'Antigravity', color: '#0066ff' },
  local: { label: 'GPU Local', color: '#15803d' },
};

function statusLabel(s: string) {
  if (s === 'done') return 'Concluída';
  if (s === 'running') return 'Rodando';
  if (s === 'failed') return 'Falhou';
  if (s === 'ready') return 'Pronta';
  return 'Aguardando';
}

export function FlowView({ refreshTick, onRefresh, onToast }: Props) {
  const [sub, setSub] = useState<'map' | 'routines' | 'runs'>('map');
  const [orch, setOrch] = useState<OrchestratorOverview | null>(() => getCached('orch'));
  const [templates, setTemplates] = useState<MissionTemplate[]>(
    () => getCached<{ items: MissionTemplate[] }>('templates')?.items ?? []
  );
  const [tasks, setTasks] = useState<ScheduledTask[]>(
    () => getCached<{ tasks: ScheduledTask[] }>('tasks')?.tasks ?? []
  );
  const [workOrders, setWorkOrders] = useState<WorkOrder[]>(
    () => getCached<{ items: WorkOrder[] }>('work_orders')?.items ?? []
  );
  const [activeMissionId, setActiveMissionId] = useState<string | null>(
    () => getCached<OrchestratorOverview>('orch')?.missions[0]?.mission.id ?? null
  );
  const [busy, setBusy] = useState<string | null>(null);

  // Popovers & Drawers (ZERO exposed forms on the canvas!)
  const [partiturasOpen, setPartiturasOpen] = useState(false);
  const [selectedTpl, setSelectedTpl] = useState<MissionTemplate | null>(null);
  const [tplRepo, setTplRepo] = useState('');
  const [tplGoal, setTplGoal] = useState('');

  const [newMissionOpen, setNewMissionOpen] = useState(false);
  const [mTitle, setMTitle] = useState('');
  const [mRepo, setMRepo] = useState('');
  const [mObj, setMObj] = useState('');

  const [leaseModal, setLeaseModal] = useState(false);
  const [lRepo, setLRepo] = useState('');
  const [lFiles, setLFiles] = useState('');
  const [lProvider, setLProvider] = useState('claude');

  const [msgModal, setMsgModal] = useState(false);
  const [msgFrom, setMsgFrom] = useState('claude');
  const [msgTo, setMsgTo] = useState('codex');
  const [msgSubj, setMsgSubj] = useState('');
  const [msgBody, setMsgBody] = useState('');

  const [notesDrawer, setNotesDrawer] = useState(false);
  const [notesRepo, setNotesRepo] = useState('');
  const [notes, setNotes] = useState<ProjectNote[]>([]);
  const [editNoteName, setEditNoteName] = useState('');
  const [editNoteContent, setEditNoteContent] = useState('');

  const [selectedNode, setSelectedNode] = useState<MissionNode | null>(null);

  async function loadAll(force = false) {
    const [o, tpls, tsk, wos] = await Promise.all([
      fetchCached('orch', () => api.orchestratorOverview(), { maxAgeMs: 20_000, force }).catch(() => null),
      fetchCached('templates', () => api.templatesList(), { maxAgeMs: 60_000, force }).catch(() => ({ items: [] })),
      fetchCached('tasks', () => api.tasksList(), { maxAgeMs: 25_000, force }).catch(() => ({ tasks: [], runs: [] })),
      fetchCached('work_orders', () => api.workOrdersList(), { maxAgeMs: 20_000, force }).catch(() => ({ items: [] })),
    ]);
    if (o) {
      setOrch(o);
      setActiveMissionId((cur) => cur ?? o.missions[0]?.mission.id ?? null);
    }
    setTemplates(tpls.items);
    setTasks(tsk.tasks);
    setWorkOrders(wos.items);
  }

  useEffect(() => {
    loadAll(refreshTick > 0);
  }, [refreshTick]);

  const activeMission: MissionWithNodes | null = useMemo(() => {
    if (!orch || orch.missions.length === 0) return null;
    return (
      orch.missions.find((m) => m.mission.id === activeMissionId) ??
      orch.missions[0] ??
      null
    );
  }, [orch, activeMissionId]);

  async function loadNotes(repo?: string) {
    try {
      const r = await api.notesList(repo?.trim() || undefined);
      setNotes(r.items);
    } catch {
      setNotes([]);
    }
  }

  function openNotesDrawer() {
    const defaultRepo = activeMission?.mission.repo_path || notesRepo;
    setNotesRepo(defaultRepo);
    setNotesDrawer(true);
    loadNotes(defaultRepo);
  }

  async function handleSaveNote(e: React.FormEvent) {
    e.preventDefault();
    if (!editNoteName.trim()) return;
    setBusy('note');
    try {
      await api.noteSave({
        repo_path: notesRepo.trim() || undefined,
        name: editNoteName.trim(),
        content: editNoteContent,
      });
      onToast(`Nota ${editNoteName.trim()}.md salva em disco.`);
      await loadNotes(notesRepo);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao salvar nota.');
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
      setNewMissionOpen(false);
      setMTitle('');
      setMObj('');
      onToast(`Missão criada com ${created.nodes.length} etapas conectadas.`);
      await loadAll();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao planejar missão.');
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
      setActiveMissionId(created.mission.id);
      setPartiturasOpen(false);
      setSelectedTpl(null);
      setTplGoal('');
      onToast(`Partitura "${selectedTpl.name}" iniciada no canvas.`);
      await loadAll();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao iniciar Partitura.');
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
          ? `${r.dispatched.length} etapa(s) disparada(s).`
          : 'Nenhuma etapa pronta para disparar agora.'
      );
      await loadAll();
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao disparar onda.');
    } finally {
      setBusy(null);
    }
  }

  async function handleAcquireLease(e: React.FormEvent) {
    e.preventDefault();
    const files = lFiles.split(',').map((s) => s.trim()).filter(Boolean);
    if (!lRepo.trim() || files.length === 0) return;
    setBusy('lease');
    try {
      const r = await api.orchestratorLeaseAcquire({
        repo_path: lRepo.trim(),
        files,
        holder_provider: lProvider,
        ttl_mins: 30,
      });
      setLeaseModal(false);
      setLFiles('');
      onToast(
        r.conflicts.length > 0
          ? `Conflito em ${r.conflicts[0].requested_file} (em uso por ${r.conflicts[0].held_by_provider}).`
          : `${r.acquired.length} arquivo(s) reservado(s) por 30 min.`
      );
      await loadAll();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao reservar arquivo.');
    } finally {
      setBusy(null);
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
        project: activeMission?.mission.title || 'Geral',
        subject: msgSubj.trim(),
        body: msgBody.trim(),
      });
      setMsgModal(false);
      setMsgSubj('');
      setMsgBody('');
      onToast(`Recado enviado para ${msgTo}.`);
      await loadAll();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao enviar recado.');
    } finally {
      setBusy(null);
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

    const edges: Array<{ from: string; to: string; x1: number; y1: number; x2: number; y2: number; active: boolean }> = [];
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
        });
      });
    });

    return { nodes, pos, edges, width: maxW, height: maxH, nodeW, nodeH };
  }, [activeMission]);

  return (
    <div>
      {/* Minimal Header */}
      <div className="st-page-head">
        <div>
          <h1 className="st-h1">Fluxo</h1>
          <p className="st-sub">Orquestre suas IAs visualmente, use Partituras prontas e compartilhe notas em disco.</p>
        </div>
        <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
          <button className="eq-btn soft sm" onClick={openNotesDrawer}>
            <FileText size={13} /> Notas .md
          </button>
          <button className="eq-btn soft sm" onClick={() => setPartiturasOpen(true)}>
            <Layers size={13} /> Partituras
          </button>
          <button className="eq-btn primary sm" onClick={() => setNewMissionOpen(true)}>
            <Plus size={13} /> Nova missão
          </button>
        </div>
      </div>

      {/* Sub-mode Switcher */}
      <div style={{ marginBottom: 16 }}>
        <div className="eq-seg">
          <button className={`eq-seg-btn ${sub === 'map' ? 'active' : ''}`} onClick={() => setSub('map')}>
            Mapa conectado
          </button>
          <button className={`eq-seg-btn ${sub === 'routines' ? 'active' : ''}`} onClick={() => setSub('routines')}>
            Rotinas ({tasks.length})
          </button>
          <button className={`eq-seg-btn ${sub === 'runs' ? 'active' : ''}`} onClick={() => setSub('runs')}>
            Execuções ({workOrders.length})
          </button>
        </div>
      </div>

      {/* SUB 1: SPATIAL CANVAS (Maestri-inspired Dot Grid + Dashed Bezier Cables) */}
      {sub === 'map' && (
        <>
          <div className="st-canvas-shell">
            <div className="st-canvas-toolbar">
              <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                {orch && orch.missions.length > 0 ? (
                  orch.missions.slice(0, 5).map((m) => (
                    <button
                      key={m.mission.id}
                      className={`eq-btn sm ${activeMission?.mission.id === m.mission.id ? 'primary' : 'soft'}`}
                      onClick={() => setActiveMissionId(m.mission.id)}
                    >
                      {m.mission.title}
                    </button>
                  ))
                ) : (
                  <span style={{ fontSize: 12.5, color: 'var(--eq-ink-3)' }}>
                    Topologia ativa das suas IAs · Escolha uma Partitura ou crie uma missão
                  </span>
                )}
              </div>

              {activeMission && (
                <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                  <button
                    className="eq-btn primary sm"
                    disabled={busy === `wave_${activeMission.mission.id}`}
                    onClick={() => handleDispatchWave(activeMission.mission.id)}
                  >
                    <Play size={12} /> Executar onda
                  </button>
                  <button
                    className="st-icon-btn"
                    title="Remover missão"
                    onClick={async () => {
                      await api.orchestratorMissionDelete(activeMission.mission.id);
                      setActiveMissionId(null);
                      onToast('Missão removida.');
                      await loadAll();
                    }}
                  >
                    <Trash2 size={13} />
                  </button>
                </div>
              )}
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
                            stroke={e.active ? '#0066ff' : 'rgba(17,17,17,0.22)'}
                            strokeWidth={e.active ? 2 : 1.5}
                            strokeDasharray="6 5"
                            className={e.active ? 'st-cable-animated' : ''}
                          />
                          <circle cx={e.x1} cy={e.y1} r={3.5} fill="#111111" />
                          <circle cx={e.x2} cy={e.y2} r={3.5} fill={e.active ? '#0066ff' : '#111111'} />
                        </g>
                      );
                    })}
                  </svg>

                  {dagLayout.nodes.map((node, idx) => {
                    const p = dagLayout.pos.get(node.id)!;
                    const em = ENGINE_META[node.assigned_engine] ?? { label: node.assigned_engine, color: '#52525b' };
                    return (
                      <div
                        key={node.id}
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
                      >
                        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
                          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 11.5, fontWeight: 600 }}>
                            <span style={{ width: 7, height: 7, borderRadius: '50%', background: em.color }} />
                            {em.label}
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
                            style={{ fontSize: 10.5, padding: '1px 7px' }}
                          >
                            {statusLabel(node.status)}
                          </span>
                        </div>
                        <div style={{ fontSize: 13, fontWeight: 600, lineHeight: 1.25, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                          {idx + 1}. {node.title}
                        </div>
                        <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                          {node.spec}
                        </div>
                      </div>
                    );
                  })}
                </div>
              ) : (
                /* Live Default Spatial Topology Canvas when no mission created yet */
                <div style={{ position: 'relative', width: 740, height: 290, margin: '0 auto' }}>
                  <svg width={740} height={290} style={{ position: 'absolute', inset: 0, pointerEvents: 'none' }}>
                    {[
                      'M 192 52 C 245 52, 245 142, 290 142',
                      'M 192 142 C 240 142, 245 142, 290 142',
                      'M 192 232 C 245 232, 245 142, 290 142',
                      'M 454 142 C 500 142, 505 84, 548 84',
                      'M 454 142 C 500 142, 505 202, 548 202',
                    ].map((d, i) => (
                      <path
                        key={i}
                        d={d}
                        fill="none"
                        stroke={i === 3 ? '#0066ff' : 'rgba(17,17,17,0.2)'}
                        strokeWidth={i === 3 ? 2 : 1.5}
                        strokeDasharray="6 5"
                        className={i === 3 ? 'st-cable-animated' : ''}
                      />
                    ))}
                  </svg>

                  {[
                    { name: 'Claude', sub: 'Arquiteto & revisão', color: '#c25e2c', top: 18 },
                    { name: 'Codex', sub: 'Implementação pesada', color: '#111111', top: 108 },
                    { name: 'Antigravity', sub: 'Pesquisa & visual', color: '#0066ff', top: 198 },
                  ].map((ag) => (
                    <div
                      key={ag.name}
                      className="st-node-card"
                      style={{ position: 'absolute', left: 16, top: ag.top, width: 176 }}
                      onClick={() => setPartiturasOpen(true)}
                    >
                      <div style={{ display: 'flex', alignItems: 'center', gap: 7, fontWeight: 600, fontSize: 13 }}>
                        <span style={{ width: 7, height: 7, borderRadius: '50%', background: ag.color }} />
                        {ag.name}
                      </div>
                      <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)', marginTop: 3 }}>{ag.sub}</div>
                    </div>
                  ))}

                  <div
                    className="st-node-card"
                    style={{
                      position: 'absolute',
                      left: 290,
                      top: 98,
                      width: 164,
                      background: '#111111',
                      color: '#ffffff',
                      borderColor: '#111111',
                      textAlign: 'center',
                    }}
                    onClick={() => setPartiturasOpen(true)}
                  >
                    <div style={{ fontSize: 13.5, fontWeight: 600 }}>Equinox Hub</div>
                    <div style={{ fontSize: 11.5, color: 'rgba(255,255,255,0.68)', marginTop: 4 }}>
                      Partituras · Memória · SLA
                    </div>
                  </div>

                  <div
                    className="st-node-card done"
                    style={{ position: 'absolute', left: 548, top: 48, width: 176 }}
                    onClick={() => setPartiturasOpen(true)}
                  >
                    <div style={{ display: 'flex', alignItems: 'center', gap: 7, fontWeight: 600, fontSize: 13 }}>
                      <span className="eq-dot green" /> GPU Local
                    </div>
                    <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)', marginTop: 3 }}>
                      Testes & resumos grátis
                    </div>
                  </div>

                  <div
                    className="st-node-card"
                    style={{ position: 'absolute', left: 548, top: 166, width: 176 }}
                    onClick={openNotesDrawer}
                  >
                    <div style={{ display: 'flex', alignItems: 'center', gap: 7, fontWeight: 600, fontSize: 13 }}>
                      <FileText size={13} /> Notas .md
                    </div>
                    <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)', marginTop: 3 }}>
                      Contexto vivo em disco
                    </div>
                  </div>
                </div>
              )}
            </div>
          </div>

          {/* Quiet 2-column Dock: Active File Locks + AI Inbox (ZERO exposed forms!) */}
          <div className="eq-grid-2">
            <div className="st-panel">
              <div className="st-row">
                <div className="st-row-left">
                  <div className="st-row-icon"><Lock size={14} /></div>
                  <div>
                    <div className="st-row-title">Arquivos em uso ({orch?.leases.length ?? 0})</div>
                    <div className="st-row-sub">Impede duas IAs de editarem o mesmo arquivo juntas.</div>
                  </div>
                </div>
                <button className="eq-btn soft sm" onClick={() => setLeaseModal(true)}>
                  + Reservar
                </button>
              </div>
              {orch?.leases.slice(0, 4).map((l) => (
                <div key={l.id} className="st-row">
                  <div style={{ minWidth: 0 }}>
                    <div className="mono" style={{ fontSize: 12.5, fontWeight: 600 }}>{l.file_pattern}</div>
                    <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                      {l.holder_provider} · {l.repo_path}
                    </div>
                  </div>
                  <button
                    className="eq-btn ghost sm"
                    onClick={async () => {
                      await api.orchestratorLeaseRelease(l.id);
                      await loadAll();
                    }}
                  >
                    Liberar
                  </button>
                </div>
              ))}
            </div>

            <div className="st-panel">
              <div className="st-row">
                <div className="st-row-left">
                  <div className="st-row-icon"><Mail size={14} /></div>
                  <div>
                    <div className="st-row-title">Recados entre IAs ({orch?.messages.length ?? 0})</div>
                    <div className="st-row-sub">Avisos entregues automaticamente no início de cada sessão.</div>
                  </div>
                </div>
                <button className="eq-btn soft sm" onClick={() => setMsgModal(true)}>
                  + Recado
                </button>
              </div>
              {orch?.messages.slice(0, 4).map((m) => (
                <div key={m.id} className="st-row">
                  <div style={{ minWidth: 0 }}>
                    <div style={{ fontSize: 13, fontWeight: 500 }}>
                      {m.subject}{' '}
                      <span style={{ color: 'var(--eq-ink-3)', fontSize: 11.5 }}>
                        ({m.from_provider} → {m.to_provider})
                      </span>
                    </div>
                    <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>{m.body}</div>
                  </div>
                  {m.status === 'unread' && (
                    <button
                      className="eq-btn ghost sm"
                      onClick={async () => {
                        await api.orchestratorMessageAck(m.id);
                        await loadAll();
                      }}
                    >
                      Lido
                    </button>
                  )}
                </div>
              ))}
            </div>
          </div>
        </>
      )}

      {/* SUB 2: ROUTINES (Clean hairline rows) */}
      {sub === 'routines' && (
        <div className="st-panel">
          <div className="st-row">
            <div className="st-row-left">
              <div>
                <div className="st-row-title">Rotinas agendadas</div>
                <div className="st-row-sub">Automações rodando por script ou GPU local antes de acionar modelos pagos.</div>
              </div>
            </div>
            <button
              className="eq-btn soft sm"
              onClick={async () => {
                const res = await api.tasksImport();
                onToast(`${res.imported} rotina(s) importada(s) do Claude/Codex.`);
                await loadAll();
              }}
            >
              Importar do Claude/Codex
            </button>
          </div>
          {tasks.length === 0 ? (
            <div className="eq-empty">Nenhuma rotina cadastrada ainda.</div>
          ) : (
            tasks.map((t) => (
              <div key={t.id} className="st-row">
                <div className="st-row-left">
                  <button
                    className={`eq-switch ${t.enabled ? 'on' : ''}`}
                    onClick={async () => {
                      await api.taskToggle(t.id, !t.enabled);
                      await loadAll();
                    }}
                  />
                  <div style={{ minWidth: 0 }}>
                    <div className="st-row-title">{t.name}</div>
                    <div className="st-row-sub">
                      {fmtCronHuman(t.schedule)} · {t.provider}
                      {t.last_status ? ` · último: ${t.last_status}` : ''}
                    </div>
                  </div>
                </div>
                <button
                  className="eq-btn soft sm"
                  onClick={async () => {
                    await api.taskRun(t.id);
                    onToast(`Rotina "${t.name}" iniciada.`);
                    await loadAll();
                  }}
                >
                  <Play size={12} /> Rodar
                </button>
              </div>
            ))
          )}
        </div>
      )}

      {/* SUB 3: EXECUTION HISTORY */}
      {sub === 'runs' && (
        <div className="st-panel">
          {workOrders.length === 0 ? (
            <div className="eq-empty">Nenhuma execução registrada ainda.</div>
          ) : (
            workOrders.slice(0, 20).map((wo) => (
              <div key={wo.id} className="st-row">
                <div style={{ minWidth: 0 }}>
                  <div className="st-row-title">{wo.title}</div>
                  <div className="st-row-sub">
                    {wo.assigned_engine} · {fmtTime(wo.created_at)}
                    {wo.frontier_tokens_saved > 0 ? ` · ~${fmtTokens(wo.frontier_tokens_saved)} tok poupados` : ''}
                  </div>
                </div>
                <span
                  className={`eq-pill ${
                    wo.status === 'succeeded' || wo.status === 'applied'
                      ? 'green'
                      : wo.status === 'running'
                        ? 'blue'
                        : 'gray'
                  }`}
                >
                  {wo.status}
                </span>
              </div>
            ))
          )}
        </div>
      )}

      {/* MODAL: PARTITURAS (Reusable Squad Blueprints) */}
      {partiturasOpen && (
        <div className="st-backdrop center" onClick={() => setPartiturasOpen(false)}>
          <div className="st-modal wide" role="dialog" aria-label="Partituras de Missão" style={{ height: 'auto' }} onClick={(e) => e.stopPropagation()}>
            <div className="st-drawer-head">
              <div>
                <h3 className="st-drawer-title">Partituras de Missão</h3>
                <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                  Squads prontos de múltiplas IAs reutilizáveis em 1 clique.
                </div>
              </div>
              <button className="st-icon-btn" aria-label="Fechar" onClick={() => setPartiturasOpen(false)}>
                <X size={14} />
              </button>
            </div>
            <div style={{ padding: 20, overflowY: 'auto', display: 'flex', flexDirection: 'column', gap: 14 }}>
              <div className="eq-grid-2">
                {templates.map((tpl) => {
                  const chosen = selectedTpl?.id === tpl.id;
                  return (
                    <div
                      key={tpl.id}
                      className="st-node-card"
                      style={{
                        borderColor: chosen ? '#111111' : 'var(--eq-line-strong)',
                        background: chosen ? '#fafafa' : '#ffffff',
                      }}
                      onClick={() => setSelectedTpl(tpl)}
                    >
                      <div style={{ fontSize: 14, fontWeight: 600 }}>{tpl.name}</div>
                      <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', marginTop: 4 }}>
                        {tpl.description}
                      </div>
                      <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap', marginTop: 10 }}>
                        {tpl.steps.map((st, idx) => (
                          <span key={idx} className="eq-pill gray" style={{ fontSize: 11 }}>
                            {idx + 1}. {ENGINE_META[st.assigned_engine]?.label ?? st.assigned_engine}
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
                    Iniciar "{selectedTpl.name}"
                  </div>
                  <div style={{ display: 'grid', gridTemplateColumns: '1fr 1.4fr', gap: 8 }}>
                    <input
                      className="eq-input mono"
                      placeholder="Pasta do projeto (ex: D:\Dev\outfight\Equinox)"
                      value={tplRepo}
                      onChange={(e) => setTplRepo(e.target.value)}
                      required
                    />
                    <input
                      className="eq-input"
                      placeholder="Objetivo (ex: Exportar relatório em CSV com testes)"
                      value={tplGoal}
                      onChange={(e) => setTplGoal(e.target.value)}
                      required
                    />
                  </div>
                  <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                    <button type="button" className="eq-btn soft" onClick={() => setSelectedTpl(null)}>
                      Cancelar
                    </button>
                    <button type="submit" className="eq-btn primary" disabled={busy === 'tpl'}>
                      <Sparkles size={13} /> {busy === 'tpl' ? 'Montando…' : 'Abrir no canvas'}
                    </button>
                  </div>
                </form>
              )}
            </div>
          </div>
        </div>
      )}

      {/* MODAL: New Custom Mission (GPU Planner) */}
      {newMissionOpen && (
        <div className="st-backdrop center" onClick={() => setNewMissionOpen(false)}>
          <div className="st-modal" onClick={(e) => e.stopPropagation()}>
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">Nova missão (planejada pela GPU local)</h3>
              <button className="st-icon-btn" onClick={() => setNewMissionOpen(false)}>
                <X size={14} />
              </button>
            </div>
            <form onSubmit={handlePlanMission} style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 10 }}>
              <input
                className="eq-input"
                placeholder="Título curto (ex: Novo checkout Stripe)"
                value={mTitle}
                onChange={(e) => setMTitle(e.target.value)}
                required
              />
              <input
                className="eq-input mono"
                placeholder="Pasta do repositório"
                value={mRepo}
                onChange={(e) => setMRepo(e.target.value)}
                required
              />
              <textarea
                className="eq-textarea"
                placeholder="Descreva o que precisa ser entregue — o Equinox divide em etapas entre Claude, Codex e GPU local."
                value={mObj}
                onChange={(e) => setMObj(e.target.value)}
                required
              />
              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                <button type="button" className="eq-btn soft" onClick={() => setNewMissionOpen(false)}>
                  Cancelar
                </button>
                <button type="submit" className="eq-btn primary" disabled={busy === 'plan'}>
                  <Sparkles size={13} /> {busy === 'plan' ? 'Quebrando etapas…' : 'Criar grafo'}
                </button>
              </div>
            </form>
          </div>
        </div>
      )}

      {/* MODAL: Reserve File Lease */}
      {leaseModal && (
        <div className="st-backdrop center" onClick={() => setLeaseModal(false)}>
          <div className="st-modal" onClick={(e) => e.stopPropagation()}>
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">Reservar arquivos</h3>
              <button className="st-icon-btn" onClick={() => setLeaseModal(false)}><X size={14} /></button>
            </div>
            <form onSubmit={handleAcquireLease} style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 10 }}>
              <div style={{ display: 'grid', gridTemplateColumns: '1fr 130px', gap: 8 }}>
                <input className="eq-input mono" placeholder="Pasta do repo" value={lRepo} onChange={(e) => setLRepo(e.target.value)} required />
                <select className="eq-input" value={lProvider} onChange={(e) => setLProvider(e.target.value)}>
                  <option value="claude">Claude</option>
                  <option value="codex">Codex</option>
                  <option value="gemini">Antigravity</option>
                  <option value="local">GPU Local</option>
                </select>
              </div>
              <input
                className="eq-input mono"
                placeholder="Arquivos separados por vírgula (ex: src/api.rs, web/src/App.tsx)"
                value={lFiles}
                onChange={(e) => setLFiles(e.target.value)}
                required
              />
              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                <button type="button" className="eq-btn soft" onClick={() => setLeaseModal(false)}>Cancelar</button>
                <button type="submit" className="eq-btn primary" disabled={busy === 'lease'}>Reservar</button>
              </div>
            </form>
          </div>
        </div>
      )}

      {/* MODAL: Send AI Inbox Message */}
      {msgModal && (
        <div className="st-backdrop center" onClick={() => setMsgModal(false)}>
          <div className="st-modal" onClick={(e) => e.stopPropagation()}>
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">Novo recado entre IAs</h3>
              <button className="st-icon-btn" onClick={() => setMsgModal(false)}><X size={14} /></button>
            </div>
            <form onSubmit={handleSendMsg} style={{ padding: 18, display: 'flex', flexDirection: 'column', gap: 10 }}>
              <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 8 }}>
                <select className="eq-input" value={msgFrom} onChange={(e) => setMsgFrom(e.target.value)}>
                  <option value="claude">De: Claude</option>
                  <option value="codex">De: Codex</option>
                  <option value="gemini">De: Antigravity</option>
                  <option value="user">De: Você</option>
                </select>
                <select className="eq-input" value={msgTo} onChange={(e) => setMsgTo(e.target.value)}>
                  <option value="codex">Para: Codex</option>
                  <option value="claude">Para: Claude</option>
                  <option value="gemini">Para: Antigravity</option>
                  <option value="all">Para: Todas</option>
                </select>
              </div>
              <input className="eq-input" placeholder="Assunto" value={msgSubj} onChange={(e) => setMsgSubj(e.target.value)} required />
              <textarea className="eq-textarea" placeholder="Instrução, contrato ou aviso para a outra IA..." value={msgBody} onChange={(e) => setMsgBody(e.target.value)} required />
              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                <button type="button" className="eq-btn soft" onClick={() => setMsgModal(false)}>Cancelar</button>
                <button type="submit" className="eq-btn primary" disabled={busy === 'msg'}>Enviar</button>
              </div>
            </form>
          </div>
        </div>
      )}

      {/* SLIDE-OVER DRAWER: Connected Project Markdown Notes (.md on disk) */}
      {notesDrawer && (
        <div className="st-backdrop" onClick={() => setNotesDrawer(false)}>
          <div className="st-drawer" onClick={(e) => e.stopPropagation()}>
            <div className="st-drawer-head">
              <div>
                <h3 className="st-drawer-title">Notas .md conectadas</h3>
                <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                  Arquivos Markdown reais em disco legíveis por todas as suas IAs.
                </div>
              </div>
              <button className="st-icon-btn" onClick={() => setNotesDrawer(false)}><X size={14} /></button>
            </div>
            <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              <div style={{ display: 'flex', gap: 8 }}>
                <input
                  className="eq-input mono"
                  placeholder="Pasta do repo (vazio = global ~/.equinox/notes)"
                  value={notesRepo}
                  onChange={(e) => setNotesRepo(e.target.value)}
                />
                <button className="eq-btn soft" onClick={() => loadNotes(notesRepo)}>Abrir</button>
              </div>

              {notes.length > 0 && (
                <div className="st-panel">
                  {notes.map((n) => (
                    <div
                      key={n.path}
                      className="st-row clickable"
                      onClick={() => {
                        setEditNoteName(n.name.replace(/\.md$/, ''));
                        setEditNoteContent(n.content);
                      }}
                    >
                      <div style={{ minWidth: 0 }}>
                        <div className="mono" style={{ fontSize: 13, fontWeight: 600 }}>{n.name}</div>
                        <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                          {n.content.slice(0, 80) || '(vazia)'}
                        </div>
                      </div>
                      <button
                        className="st-icon-btn"
                        onClick={async (e) => {
                          e.stopPropagation();
                          await api.noteDelete(n.name, notesRepo.trim() || undefined);
                          await loadNotes(notesRepo);
                        }}
                      >
                        <Trash2 size={13} />
                      </button>
                    </div>
                  ))}
                </div>
              )}

              <form onSubmit={handleSaveNote} className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                <div className="st-section-label">Editor Markdown</div>
                <input
                  className="eq-input mono"
                  placeholder="nome-da-nota (gera .md automaticamente)"
                  value={editNoteName}
                  onChange={(e) => setEditNoteName(e.target.value)}
                  required
                />
                <textarea
                  className="eq-textarea mono"
                  style={{ minHeight: 190 }}
                  placeholder="# Decisões do projeto&#10;- Contrato da API&#10;- Pendências para o Codex..."
                  value={editNoteContent}
                  onChange={(e) => setEditNoteContent(e.target.value)}
                />
                <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
                  <button className="eq-btn primary sm" type="submit" disabled={busy === 'note'}>
                    <Check size={13} /> Salvar .md em disco
                  </button>
                </div>
              </form>
            </div>
          </div>
        </div>
      )}

      {/* SLIDE-OVER DRAWER: Mission Node Inspector */}
      {selectedNode && (
        <div className="st-backdrop" onClick={() => setSelectedNode(null)}>
          <div className="st-drawer" onClick={(e) => e.stopPropagation()}>
            <div className="st-drawer-head">
              <div>
                <h3 className="st-drawer-title">{selectedNode.title}</h3>
                <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                  Motor: {ENGINE_META[selectedNode.assigned_engine]?.label ?? selectedNode.assigned_engine} ·{' '}
                  {statusLabel(selectedNode.status)}
                </div>
              </div>
              <button className="st-icon-btn" onClick={() => setSelectedNode(null)}><X size={14} /></button>
            </div>
            <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              <div className="st-panel-pad">
                <div className="st-section-label" style={{ marginBottom: 6 }}>Instrução da etapa</div>
                <div style={{ fontSize: 13.5, whiteSpace: 'pre-wrap' }}>{selectedNode.spec}</div>
              </div>
              {selectedNode.output_summary && (
                <div className="st-panel-pad">
                  <div className="st-section-label" style={{ marginBottom: 6 }}>Resultado</div>
                  <pre className="eq-code-box">{selectedNode.output_summary}</pre>
                </div>
              )}
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
