import { useEffect, useMemo, useRef, useState } from 'react';
import {
  Activity,
  Check,
  Cpu,
  FileText,
  Layers,
  Lock,
  Mail,
  Play,
  Plus,
  RefreshCw,
  ShieldCheck,
  Sparkles,
  Trash2,
  X,
  Zap,
} from 'lucide-react';
import {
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
  TopologyProviderNode,
  WorkOrder,
} from '../api';
import { fetchCached, getCached } from '../cache';
import { useLocale } from '../i18n';
import { MasterRelayPanel } from '../components/MasterRelayPanel';
import { Overlay } from '../components/Overlay';

interface Props {
  refreshTick: number;
  onRefresh: () => void;
  onToast: (msg: string) => void;
}

const ENGINE_META: Record<string, { label: string; color: string }> = {
  claude: { label: 'Claude', color: '#c25e2c' },
  codex: { label: 'Codex', color: 'var(--eq-ink-1)' },
  gemini: { label: 'Antigravity', color: '#0066ff' },
  local: { label: 'GPU Local', color: '#15803d' },
};

function statusLabel(s: string, en = false) {
  if (s === 'done') return en ? 'Done' : 'Concluída';
  if (s === 'running') return en ? 'Running' : 'Rodando';
  if (s === 'failed') return en ? 'Failed' : 'Falhou';
  if (s === 'ready') return en ? 'Ready' : 'Pronta';
  return en ? 'Waiting' : 'Aguardando';
}

export function FlowView({ refreshTick, onRefresh, onToast }: Props) {
  const { t, locale } = useLocale();
  const isEn = locale === 'en';
  const [expandedMsgs, setExpandedMsgs] = useState<Record<string, boolean>>({});
  const [sub, setSub] = useState<'map' | 'relay' | 'routines' | 'runs'>('map');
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
  const [topology, setTopology] = useState<LiveTopologySnapshot | null>(() => getCached('topology'));
  const [activeMissionId, setActiveMissionId] = useState<string | null>(null);
  const [inspectedProvider, setInspectedProvider] = useState<string | null>(null);
  const [gpuInspectorOpen, setGpuInspectorOpen] = useState(false);
  const [selectedWo, setSelectedWo] = useState<WorkOrder | null>(null);
  const [woBusy, setWoBusy] = useState<string | null>(null);
  const [refreshingTopo, setRefreshingTopo] = useState(false);
  const flowDebounceRef = useRef<number | null>(null);
  const lastRefreshTickRef = useRef(refreshTick);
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

  async function loadTopology(force = false) {
    if (force) setRefreshingTopo(true);
    try {
      const t = await fetchCached('topology', () => api.orchestratorTopology(), {
        maxAgeMs: 6_000,
        force,
      });
      setTopology(t);
    } catch {
      // keep existing topology snapshot
    } finally {
      setRefreshingTopo(false);
    }
  }

  async function loadAll(force = false) {
    // Keep Flow initial load <=2 requests on the default map view; load routines/runs/partituras lazily on demand!
    const [o, topo] = await Promise.all([
      fetchCached('orch', () => api.orchestratorOverview(), { maxAgeMs: 20_000, force }).catch(() => null),
      fetchCached('topology', () => api.orchestratorTopology(), { maxAgeMs: 6_000, force }).catch(() => null),
    ]);
    if (o) setOrch(o);
    if (topo) setTopology(topo);

    if (sub === 'routines') {
      const tsk = await fetchCached('tasks', () => api.tasksList(), { maxAgeMs: 25_000, force }).catch(() => null);
      if (tsk) setTasks(tsk.tasks);
    } else if (sub === 'runs') {
      const wos = await fetchCached('work_orders', () => api.workOrdersList(), { maxAgeMs: 20_000, force }).catch(() => null);
      if (wos) setWorkOrders(wos.items);
    }
  }

  // Warm tab counts in background after initial paint so Routines/Runs pills never display stale `(0)`!
  useEffect(() => {
    const id = window.setTimeout(() => {
      if (workOrders.length === 0) {
        fetchCached('work_orders', () => api.workOrdersList(), { maxAgeMs: 25_000 })
          .then((wos) => setWorkOrders(wos.items))
          .catch(() => {});
      }
      if (tasks.length === 0) {
        fetchCached('tasks', () => api.tasksList(), { maxAgeMs: 30_000 })
          .then((tsk) => setTasks(tsk.tasks))
          .catch(() => {});
      }
    }, 350);
    return () => window.clearTimeout(id);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    if (partiturasOpen && templates.length === 0) {
      fetchCached('templates', () => api.templatesList(), { maxAgeMs: 60_000 })
        .then((r) => setTemplates(r.items))
        .catch(() => {});
    }
  }, [partiturasOpen]);

  useEffect(() => {
    const isActualRefresh = refreshTick !== lastRefreshTickRef.current;
    lastRefreshTickRef.current = refreshTick;
    loadAll(isActualRefresh);
  }, [refreshTick, sub]);

  // Real-time SSE push updates for live topology & local GPU FIFO queue (debounced 350ms, zero polling!)
  useEffect(() => {
    const onFlow = () => {
      if (flowDebounceRef.current) window.clearTimeout(flowDebounceRef.current);
      flowDebounceRef.current = window.setTimeout(() => {
        loadTopology(true);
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
      onToast(
        t(
          `Missão criada com ${created.nodes.length} etapas conectadas.`,
          `Mission created with ${created.nodes.length} connected steps.`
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
      setActiveMissionId(created.mission.id);
      setPartiturasOpen(false);
      setSelectedTpl(null);
      setTplGoal('');
      onToast(
        t(
          `Partitura "${selectedTpl.name}" iniciada no canvas.`,
          `Template "${selectedTpl.name}" launched on canvas.`
        )
      );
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
          <h1 className="st-h1">{t('Fluxo', 'Flow')}</h1>
          <p className="st-sub">{t('Orquestre suas IAs visualmente, use Partituras prontas e compartilhe notas em disco.', 'Orchestrate your AIs visually, launch mission templates, and share notes on disk.')}</p>
        </div>
        <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
          <button className="eq-btn soft sm" onClick={openNotesDrawer}>
            <FileText size={13} /> {t('Notas .md', 'Notes .md')}
          </button>
          <button className="eq-btn soft sm" onClick={() => setPartiturasOpen(true)}>
            <Layers size={13} /> {t('Partituras', 'Templates')}
          </button>
          <button className="eq-btn primary sm" onClick={() => setNewMissionOpen(true)}>
            <Plus size={13} /> {t('Nova missão', 'New mission')}
          </button>
        </div>
      </div>

      {/* Sub-mode Switcher */}
      <div style={{ marginBottom: 16 }}>
        <div className="eq-seg">
          <button className={`eq-seg-btn ${sub === 'map' ? 'active' : ''}`} onClick={() => setSub('map')}>
            {t('Mapa conectado', 'Connected map')}
          </button>
          <button className={`eq-seg-btn ${sub === 'relay' ? 'active' : ''}`} onClick={() => setSub('relay')}>
            {t('Relay & Watchdog', 'Relay & Watchdog')}
          </button>
          <button className={`eq-seg-btn ${sub === 'routines' ? 'active' : ''}`} onClick={() => setSub('routines')}>
            {t('Rotinas', 'Routines')} ({tasks.length})
          </button>
          <button className={`eq-seg-btn ${sub === 'runs' ? 'active' : ''}`} onClick={() => setSub('runs')}>
            {t('Execuções', 'Runs')} ({workOrders.length})
          </button>
        </div>
      </div>

      {/* SUB 1: SPATIAL CANVAS (Maestri-inspired Dot Grid + Dashed Bezier Cables) */}
      {sub === 'map' && (
        <>
          <div className="st-canvas-shell">
            <div className="st-canvas-toolbar">
              <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                <button
                  className={`eq-btn sm ${!activeMission ? 'primary' : 'soft'}`}
                  onClick={() => setActiveMissionId(null)}
                >
                  <Activity size={12} /> {t('Topologia ao vivo', 'Live topology')}
                </button>
                {orch &&
                  orch.missions.slice(0, 4).map((m) => (
                    <button
                      key={m.mission.id}
                      className={`eq-btn sm ${activeMission?.mission.id === m.mission.id ? 'primary' : 'soft'}`}
                      onClick={() => setActiveMissionId(m.mission.id)}
                    >
                      {m.mission.title}
                    </button>
                  ))}
              </div>

              {activeMission ? (
                <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                  <button
                    className="eq-btn primary sm"
                    disabled={busy === `wave_${activeMission.mission.id}`}
                    onClick={() => handleDispatchWave(activeMission.mission.id)}
                  >
                    <Play size={12} /> {t('Executar onda', 'Run wave')}
                  </button>
                  <button
                    className="st-icon-btn"
                    title={t('Remover missão', 'Delete mission')}
                    aria-label={t('Remover missão', 'Delete mission')}
                    onClick={async () => {
                      await api.orchestratorMissionDelete(activeMission.mission.id);
                      setActiveMissionId(null);
                      onToast(t('Missão removida.', 'Mission deleted.'));
                      await loadAll(true);
                    }}
                  >
                    <Trash2 size={13} />
                  </button>
                </div>
              ) : (
                <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                  {topology && (
                    <span style={{ fontSize: 12, color: 'var(--eq-ink-2)', display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                      <span className={`eq-dot ${topology.local_gpu.busy || topology.hub.active_ais > 0 ? 'green' : 'gray'}`} />
                      <span>
                        {topology.hub.active_ais > 0
                          ? t(`${topology.hub.active_ais} IA(s) ativa(s)`, `${topology.hub.active_ais} active AI(s)`)
                          : t('IAs em espera', 'AIs idle')}
                      </span>
                      <span style={{ color: 'var(--eq-ink-4)' }}>·</span>
                      <span>
                        {topology.local_gpu.active_economy?.running_shadow
                          ? t('Shadow Copilot ativo', 'Shadow Copilot active')
                          : topology.local_gpu.running_count > 0 || topology.local_gpu.queued_count > 0
                            ? t(
                                `Fila local: ${topology.local_gpu.running_count} rodando, ${topology.local_gpu.queued_count} aguardando`,
                                `Local queue: ${topology.local_gpu.running_count} running, ${topology.local_gpu.queued_count} queued`
                              )
                            : topology.local_gpu.arena_running
                              ? t(`Arena local ${topology.local_gpu.arena_percent}%`, `Local Arena ${topology.local_gpu.arena_percent}%`)
                              : t('Fila local livre', 'Local queue idle')}
                      </span>
                    </span>
                  )}
                  {topology?.local_gpu.active_economy && (
                    <>
                      <button
                        className={`eq-btn sm ${topology.local_gpu.active_economy.enabled ? 'soft' : 'ghost'}`}
                        style={{
                          fontSize: 11.5,
                          gap: 5,
                          borderColor: topology.local_gpu.active_economy.enabled ? 'var(--eq-green)' : undefined,
                          color: topology.local_gpu.active_economy.enabled ? 'var(--eq-green)' : undefined,
                        }}
                        title={t(
                          'Quando ligada, a GPU ociosa pede trabalho proativamente às IAs ativas e roda Shadow Pre-Review grátis ($0)',
                          'When enabled, your idle GPU proactively requests atomic slices and runs free Shadow Pre-Reviews ($0)'
                        )}
                        disabled={busy === 'ae_toggle'}
                        onClick={async () => {
                          const next = !topology.local_gpu.active_economy!.enabled;
                          setBusy('ae_toggle');
                          try {
                            await api.activeEconomyConfig({ enabled: next });
                            onToast(
                              next
                                ? t('Economia Ativa ligada — GPU ociosa agora pede trabalho às IAs ativas!', 'Active Economy enabled — idle GPU now requests work from active AIs!')
                                : t('Economia Ativa pausada.', 'Active Economy paused.')
                            );
                            await loadTopology(true);
                          } finally {
                            setBusy(null);
                          }
                        }}
                      >
                        <Zap size={11} />
                        {topology.local_gpu.active_economy.enabled ? t('Economia Ativa', 'Active Economy') : t('Passiva', 'Passive')}
                      </button>
                      <button
                        className="eq-btn primary sm"
                        style={{ fontSize: 11.5, gap: 5 }}
                        disabled={busy === 'ae_trigger' || topology.local_gpu.active_economy.running_shadow}
                        onClick={async () => {
                          setBusy('ae_trigger');
                          try {
                            const r = await api.activeEconomyTrigger(true);
                            onToast(r.message || t('Pedindo trabalho às IAs ativas…', 'Requesting work from active AIs…'));
                            await loadTopology(true);
                          } catch (err) {
                            onToast(err instanceof Error ? err.message : t('Erro ao acionar Economia Ativa.', 'Failed to trigger Active Economy.'));
                          } finally {
                            setBusy(null);
                          }
                        }}
                      >
                        <Sparkles size={11} />
                        {topology.local_gpu.active_economy.running_shadow ? t('Revisando…', 'Reviewing…') : t('Pedir trabalho', 'Request work')}
                      </button>
                    </>
                  )}
                  <button
                    className="st-icon-btn"
                    title={t('Atualizar topologia agora', 'Refresh live topology')}
                    aria-label={t('Atualizar topologia', 'Refresh topology')}
                    disabled={refreshingTopo}
                    onClick={() => loadTopology(true)}
                  >
                    <RefreshCw size={12} className={refreshingTopo ? 'spin' : ''} />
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
                            stroke={e.active ? 'var(--eq-blue)' : 'var(--eq-cable-muted)'}
                            strokeWidth={e.active ? 2 : 1.5}
                            strokeDasharray="6 5"
                            className={e.active ? 'st-cable-animated' : ''}
                          />
                          <circle cx={e.x1} cy={e.y1} r={3.5} fill="var(--eq-ink-1)" />
                          <circle cx={e.x2} cy={e.y2} r={3.5} fill={e.active ? 'var(--eq-blue)' : 'var(--eq-ink-1)'} />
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
                /* Live Spatial Topology Canvas: real activity per AI node + real-time Local GPU FIFO queue! */
                (() => {
                  const fallbackProviders: TopologyProviderNode[] = [
                    {
                      provider: 'claude',
                      label: 'Claude',
                      state: 'idle',
                      active_count: 0,
                      attention_count: 0,
                      current_project: null,
                      current_activity_pt: 'Arquiteto & revisão',
                      meta_pt: 'Carregando sessões…',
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
                      current_activity_pt: 'Implementação pesada',
                      meta_pt: 'Carregando sessões…',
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
                      current_activity_pt: 'Pesquisa & visual',
                      meta_pt: 'Carregando sessões…',
                      owns_local_job: false,
                      sessions: [],
                    },
                  ];
                  const provNodes = topology?.providers?.length ? topology.providers : fallbackProviders;
                  const hub = topology?.hub;
                  const gpu = topology?.local_gpu;
                  const gpuBusy = Boolean(gpu?.busy || gpu?.arena_running);
                  const gpuRun0 = gpu?.running_jobs?.[0] ?? null;
                  const gpuQueued = gpu?.queued_jobs ?? [];
                  const gpuLast = gpu?.recent_jobs?.[0] ?? null;

                  const leftTops = [12, 138, 264];
                  const leftCenterYs = [69, 195, 321];
                  const hubCenterY = 195;
                  const gpuCenterY = 118;
                  const notesCenterY = 304;

                  const vramFreeGb =
                    gpu?.vram_free_mb != null ? (gpu.vram_free_mb / 1024).toFixed(1) : null;
                  const ramFreeGb = gpu ? (gpu.ram_free_mb / 1024).toFixed(1) : null;

                  const translateNodeActivity = (raw: string | null | undefined, fallbackEn: string) => {
                    if (!raw) return isEn ? fallbackEn : '';
                    if (!isEn) return raw;
                    return raw
                      .replace(/ativo agora · clique para inspecionar\.?/gi, 'active now · click to inspect.')
                      .replace(/Sem sessões ativas/gi, 'No active sessions')
                      .replace(/Carregando sessões…/gi, 'Loading sessions…')
                      .replace(/Pesquisa & visual/gi, 'Research & visual')
                      .replace(/Edições & testes/gi, 'Edits & tests')
                      .replace(/Arquitetura & código/gi, 'Architecture & code');
                  };

                  return (
                    <>
                      {/* MOBILE-FIRST VERTICAL TOPOLOGY (Zero dangling horizontal SVG cables on <=760px!) */}
                      <div className="st-topo-mobile">
                        <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
                          {provNodes.slice(0, 3).map((pn) => {
                            const em = ENGINE_META[pn.provider] ?? { label: pn.label, color: 'var(--eq-ink-2)' };
                            const pillClass = pn.state === 'working' ? 'blue' : pn.state === 'attention' ? 'amber' : 'gray';
                            const pillText =
                              pn.state === 'working'
                                ? pn.active_count > 1
                                  ? t(`${pn.active_count} ativas`, `${pn.active_count} active`)
                                  : t('Trabalhando', 'Working')
                                : pn.state === 'attention'
                                  ? t('Atenção', 'Attention')
                                  : t('Livre', 'Idle');
                            return (
                              <div
                                key={`mob-${pn.provider}`}
                                className="st-node-card"
                                style={{ padding: '10px 12px', display: 'flex', flexDirection: 'column', gap: 4 }}
                                onClick={() => setInspectedProvider(pn.provider)}
                              >
                                <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8 }}>
                                  <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontWeight: 600, fontSize: 13 }}>
                                    <span style={{ width: 8, height: 8, borderRadius: '50%', background: em.color }} />
                                    {pn.label}
                                  </span>
                                  <span className={`eq-pill ${pillClass}`} style={{ fontSize: 10.5 }}>{pillText}</span>
                                </div>
                                <div style={{ fontSize: 12, color: 'var(--eq-ink-2)' }}>
                                  {pn.current_project
                                    ? pn.current_project === 'Sessões gerais'
                                      ? t('Sessões gerais', 'General sessions')
                                      : pn.current_project
                                    : translateNodeActivity(pn.meta_pt, 'Synced')}
                                </div>
                              </div>
                            );
                          })}
                        </div>

                        <div className="st-topo-mob-connector" aria-hidden="true">
                          ↓ {t('Roteamento MCP & Hooks', 'MCP & Hooks Routing')} ↓
                        </div>

                        <div
                          className="st-node-card"
                          style={{
                            background: '#16161a',
                            color: '#f4f4f5',
                            borderColor: 'var(--eq-line-strong)',
                            padding: '12px 14px',
                            display: 'flex',
                            justifyContent: 'space-between',
                            alignItems: 'center',
                            gap: 10,
                          }}
                          onClick={() => setPartiturasOpen(true)}
                        >
                          <div>
                            <div style={{ fontSize: 13.5, fontWeight: 600 }}>Equinox Hub</div>
                            <div style={{ fontSize: 11.5, color: 'rgba(244,244,245,0.78)' }}>
                              {hub
                                ? t(`${hub.active_ais} IA(s) ativa(s) · ${hub.leases_count} trava(s)`, `${hub.active_ais} active AI(s) · ${hub.leases_count} lock(s)`)
                                : t('Sincronizando hub…', 'Syncing hub…')}
                            </div>
                          </div>
                          <span style={{ fontSize: 11, color: '#4ade80', fontWeight: 600 }}>
                            {hub && hub.tokens_saved_total > 0
                              ? t(`~${fmtTokens(hub.tokens_saved_total)} tok`, `~${fmtTokens(hub.tokens_saved_total)} saved`)
                              : 'FIFO'}
                          </span>
                        </div>

                        <div className="st-topo-mob-connector" aria-hidden="true">
                          ↓ {t('GPU Local ($0) & Cérebro', 'Local GPU ($0) & Brain')} ↓
                        </div>

                        <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 8 }}>
                          <div className="st-node-card" style={{ padding: '10px 12px' }} onClick={() => setGpuInspectorOpen(true)}>
                            <div style={{ fontWeight: 600, fontSize: 12.5 }}>{t('GPU Local', 'Local GPU')}</div>
                            <div className="mono" style={{ fontSize: 11, color: 'var(--eq-ink-2)', marginTop: 2, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                              {gpu?.model || t('Inativa', 'Offline')}
                            </div>
                            <div style={{ fontSize: 10.5, color: 'var(--eq-green)', marginTop: 4 }}>
                              {gpuBusy ? t('Executando', 'Running') : t('Livre · $0', 'Idle · $0')}
                            </div>
                          </div>
                          <div className="st-node-card" style={{ padding: '10px 12px' }} onClick={openNotesDrawer}>
                            <div style={{ fontWeight: 600, fontSize: 12.5 }}>{t('Notas & Memória', 'Notes & Memory')}</div>
                            <div style={{ fontSize: 11, color: 'var(--eq-ink-2)', marginTop: 2 }}>
                              {hub ? `${hub.memories_count} mem · ${hub.notes_count} .md` : 'SQLite'}
                            </div>
                            <div style={{ fontSize: 10.5, color: 'var(--eq-ink-3)', marginTop: 4 }}>
                              {t('Abrir editor', 'Open editor')}
                            </div>
                          </div>
                        </div>
                      </div>

                      {/* DESKTOP LIVE WIRED TOPOLOGY */}
                      <div className="st-topo-desktop" style={{ position: 'relative', width: 868, height: 392, margin: '0 auto' }}>
                      <svg
                        className="st-topo-cables-desktop"
                        width={868}
                        height={392}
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
                                strokeWidth={active ? 2.2 : 1.4}
                                strokeDasharray="6 5"
                                className={active ? 'st-cable-animated' : ''}
                              />
                              <circle cx={262} cy={y1} r={3.5} fill={active ? stroke : '#71717a'} />
                            </g>
                          );
                        })}

                        {/* Cable: Equinox Hub -> GPU Local */}
                        <path
                          d={`M 514 ${hubCenterY} C 550 ${hubCenterY}, 550 ${gpuCenterY}, 584 ${gpuCenterY}`}
                          fill="none"
                          stroke={gpuBusy ? '#15803d' : 'rgba(21,128,61,0.34)'}
                          strokeWidth={gpuBusy ? 2.5 : 1.6}
                          strokeDasharray="6 5"
                          className={gpuBusy ? 'st-cable-animated' : ''}
                        />
                        <circle cx={584} cy={gpuCenterY} r={3.5} fill={gpuBusy ? '#15803d' : '#71717a'} />

                        {/* Cable: Equinox Hub -> Notas .md & Memória */}
                        <path
                          d={`M 514 ${hubCenterY} C 550 ${hubCenterY}, 550 ${notesCenterY}, 584 ${notesCenterY}`}
                          fill="none"
                          stroke={(hub?.leases_count ?? 0) > 0 ? 'var(--eq-blue)' : 'var(--eq-cable-muted)'}
                          strokeWidth={(hub?.leases_count ?? 0) > 0 ? 1.8 : 1.4}
                          strokeDasharray="6 5"
                          className={(hub?.leases_count ?? 0) > 0 ? 'st-cable-animated' : ''}
                        />
                        <circle cx={584} cy={notesCenterY} r={3.5} fill="var(--eq-ink-3)" />
                        <circle cx={338} cy={hubCenterY} r={3.5} fill="var(--eq-ink-1)" />
                        <circle cx={514} cy={hubCenterY} r={3.5} fill="var(--eq-ink-1)" />
                      </svg>

                      {/* LEFT COLUMN: Live Claude / Codex / Antigravity Nodes */}
                      {provNodes.slice(0, 3).map((pn, i) => {
                        const em = ENGINE_META[pn.provider] ?? { label: pn.label, color: '#52525b' };
                        const cardStateClass =
                          pn.state === 'working'
                            ? 'running'
                            : pn.state === 'attention'
                              ? 'failed'
                              : '';
                        const pillClass =
                          pn.state === 'working'
                            ? 'blue'
                            : pn.state === 'attention'
                              ? 'amber'
                              : 'gray';
                        const pillText =
                          pn.state === 'working'
                            ? pn.active_count > 1
                              ? t(`${pn.active_count} ativas`, `${pn.active_count} active`)
                              : t('Trabalhando', 'Working')
                            : pn.state === 'attention'
                              ? t('Atenção', 'Attention')
                              : t('Livre', 'Idle');

                        const cur = (pn.currency === 'BRL' ? 'BRL' : 'USD') as 'USD' | 'BRL';
                        const fx = pn.usd_to_brl || 5.8;
                        const planUsd = pn.monthly_plan_usd ?? 0;
                        const tok30 = pn.tokens_30d ?? 0;
                        const roiMult = pn.roi_multiplier ?? 0;
                        const roiColor =
                          planUsd <= 0
                            ? 'var(--eq-ink-3)'
                            : roiMult >= 2.0
                              ? '#15803d'
                              : roiMult >= 0.85
                                ? 'var(--eq-ink-2)'
                                : '#b45309';

                        return (
                          <div
                            key={pn.provider}
                            className={`st-node-card ${cardStateClass}`}
                            style={{
                              position: 'absolute',
                              left: 14,
                              top: leftTops[i],
                              width: 248,
                              height: 114,
                              padding: '9px 12px',
                              display: 'flex',
                              flexDirection: 'column',
                              justifyContent: 'space-between',
                              borderColor:
                                pn.state === 'attention'
                                  ? 'rgba(217,119,6,0.55)'
                                  : pn.owns_local_job
                                    ? 'rgba(21,128,61,0.55)'
                                    : undefined,
                            }}
                            onClick={() => setInspectedProvider(pn.provider)}
                            title={t('Clique para inspecionar sessões, plano, tokens e ROI desta IA', 'Click to inspect sessions, plan, tokens & ROI for this AI')}
                          >
                            <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
                              <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontWeight: 600, fontSize: 12.5 }}>
                                <span style={{ width: 7, height: 7, borderRadius: '50%', background: em.color }} />
                                {pn.label}
                              </span>
                              <div style={{ display: 'flex', alignItems: 'center', gap: 4 }}>
                                {pn.owns_local_job && (
                                  <span className="eq-pill green" style={{ fontSize: 9.5, padding: '1px 5px' }}>
                                    → GPU
                                  </span>
                                )}
                                <span className={`eq-pill ${pillClass}`} style={{ fontSize: 10, padding: '1px 6px' }}>
                                  {pillText}
                                </span>
                              </div>
                            </div>

                            <div>
                              <div
                                style={{
                                  fontSize: 11.5,
                                  fontWeight: pn.current_project ? 600 : 500,
                                  color: pn.current_project ? 'var(--eq-ink)' : 'var(--eq-ink-2)',
                                  overflow: 'hidden',
                                  textOverflow: 'ellipsis',
                                  whiteSpace: 'nowrap',
                                }}
                              >
                                {pn.current_project
                                  ? pn.current_project === 'Sessões gerais'
                                    ? t('Sessões gerais', 'General sessions')
                                    : pn.current_project
                                  : translateNodeActivity(pn.meta_pt, 'Synced')}
                              </div>
                              <div
                                style={{
                                  fontSize: 10.5,
                                  color: 'var(--eq-ink-3)',
                                  overflow: 'hidden',
                                  textOverflow: 'ellipsis',
                                  whiteSpace: 'nowrap',
                                  marginTop: 1,
                                }}
                              >
                                {translateNodeActivity(pn.current_activity_pt, 'Ready')}
                              </div>
                            </div>

                            {/* Live Economics & Weekly Pacing Strip */}
                            <div
                              style={{
                                display: 'flex',
                                alignItems: 'center',
                                justifyContent: 'space-between',
                                gap: 4,
                                paddingTop: 5,
                                borderTop: '1px solid var(--eq-line)',
                                fontSize: 10,
                                fontVariantNumeric: 'tabular-nums',
                              }}
                            >
                              <span style={{ color: 'var(--eq-ink-2)', fontWeight: 600 }}>
                                {planUsd > 0 ? fmtMoney(planUsd, cur, fx, { decimals: 0 }) : t('Grátis', 'Free')}
                                <span style={{ color: 'var(--eq-ink-3)', fontWeight: 400 }}>
                                  {tok30 > 0 ? ` · ${fmtTokens(tok30)}` : ''}
                                </span>
                              </span>
                              <span style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                                <span style={{ fontWeight: 700, color: roiColor }}>
                                  {planUsd > 0 ? `${roiMult.toFixed(1)}×` : '—'}
                                </span>
                                {pn.adaptive_level != null && (
                                  <span
                                    className="mono"
                                    style={{
                                      fontSize: 9.5,
                                      padding: '0 4px',
                                      borderRadius: 4,
                                      background: 'var(--eq-canvas)',
                                      border: '1px solid var(--eq-line)',
                                      color: 'var(--eq-ink-2)',
                                    }}
                                  >
                                    L{pn.adaptive_level}
                                  </span>
                                )}
                              </span>
                            </div>
                          </div>
                        );
                      })}

                      {/* CENTER COLUMN: Live Equinox Hub */}
                      <div
                        className="st-node-card"
                        style={{
                          position: 'absolute',
                          left: 338,
                          top: 131,
                          width: 176,
                          height: 128,
                          background: '#16161a',
                          color: '#f4f4f5',
                          borderColor: 'var(--eq-line-strong)',
                          boxShadow: 'var(--eq-shadow-float)',
                          padding: '13px 14px',
                          display: 'flex',
                          flexDirection: 'column',
                          justifyContent: 'space-between',
                        }}
                        onClick={() => setPartiturasOpen(true)}
                        title={t('Abrir Partituras de Missão', 'Open Mission Templates')}
                      >
                        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
                          <span style={{ fontSize: 13.5, fontWeight: 600 }}>Equinox Hub</span>
                          <span className={`eq-dot ${gpuBusy || (hub?.active_ais ?? 0) > 0 ? 'green' : 'gray'}`} />
                        </div>
                        <div style={{ fontSize: 11, color: 'rgba(255,255,255,0.78)', lineHeight: 1.45, fontVariantNumeric: 'tabular-nums' }}>
                          <div>
                            {hub
                              ? t(`${hub.active_ais} IA(s) ativa(s) · ${hub.leases_count} trava(s)`, `${hub.active_ais} active AI(s) · ${hub.leases_count} lock(s)`)
                              : t('Sincronizando hub…', 'Syncing hub…')}
                          </div>
                          <div>
                            {hub
                              ? t(`${hub.unread_messages} recado(s) · ${hub.pending_handoffs} bastão`, `${hub.unread_messages} msg(s) · ${hub.pending_handoffs} handoff`)
                              : t('Partituras · SLA 150s', 'Templates · 150s SLA')}
                          </div>
                        </div>
                        <div style={{ fontSize: 10.5, color: '#4ade80', fontWeight: 600, fontVariantNumeric: 'tabular-nums' }}>
                          {hub && hub.tokens_saved_total > 0
                            ? t(`~${fmtTokens(hub.tokens_saved_total)} tok poupados`, `~${fmtTokens(hub.tokens_saved_total)} tok saved`)
                            : t('Memória & Fila FIFO', 'Memory & FIFO Queue')}
                        </div>
                      </div>

                      {/* RIGHT TOP: Live GPU Local + Embedded Real-Time FIFO Queue! */}
                      <div
                        className={`st-node-card ${gpuBusy ? 'running' : 'done'}`}
                        style={{
                          position: 'absolute',
                          left: 584,
                          top: 14,
                          width: 270,
                          height: 196,
                          padding: '11px 13px',
                          display: 'flex',
                          flexDirection: 'column',
                          justifyContent: 'space-between',
                          borderColor: gpuBusy ? '#15803d' : undefined,
                          boxShadow: gpuBusy ? '0 0 0 3px rgba(21,128,61,0.12)' : undefined,
                        }}
                        onClick={() => setGpuInspectorOpen(true)}
                        title={t('Clique para inspecionar a execução e a fila FIFO da GPU local', 'Click to inspect local GPU execution & FIFO queue')}
                      >
                        {/* Header: Model + Queue Pill */}
                        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
                          <div style={{ display: 'flex', alignItems: 'center', gap: 6, minWidth: 0 }}>
                            <span className={`eq-dot ${gpuBusy ? 'green' : gpu?.engine_status === 'offline' ? 'gray' : 'green'}`} />
                            <span style={{ fontWeight: 600, fontSize: 12.5 }}>{t('GPU Local', 'Local GPU')}</span>
                          </div>
                          <span
                            className={`eq-pill ${
                              gpu && (gpu.running_count > 0 || gpu.queued_count > 0 || gpu.active_economy?.running_shadow)
                                ? 'blue'
                                : gpu?.arena_running
                                  ? 'amber'
                                  : 'green'
                            }`}
                            style={{ fontSize: 10, padding: '1px 6px', fontVariantNumeric: 'tabular-nums' }}
                          >
                            {gpu?.arena_running
                              ? `Arena ${gpu.arena_percent}%`
                              : gpu && (gpu.running_count > 0 || gpu.queued_count > 0)
                                ? t(`${gpu.running_count} rodando · ${gpu.queued_count} fila`, `${gpu.running_count} running · ${gpu.queued_count} queued`)
                                : gpu?.active_economy?.running_shadow
                                  ? t('Shadow ativo', 'Shadow active')
                                  : t('Livre · 0 fila', 'Idle · 0 queued')}
                          </span>
                        </div>

                        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', fontSize: 11, color: 'var(--eq-ink-3)' }}>
                          <span className="mono" style={{ fontWeight: 600, color: 'var(--eq-ink-2)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                            {gpu?.model || 'Ollama local'}
                          </span>
                          <span style={{ fontVariantNumeric: 'tabular-nums', flexShrink: 0 }}>
                            {vramFreeGb ? `${vramFreeGb} GB VRAM` : ramFreeGb ? `${ramFreeGb} GB RAM` : '$0'}
                          </span>
                        </div>

                        {/* Current Execution Slot */}
                        <div
                          style={{
                            padding: '6px 8px',
                            borderRadius: 8,
                            background: gpuRun0 || gpu?.arena_running ? 'rgba(0, 102, 255, 0.06)' : 'var(--eq-canvas)',
                            border: '1px solid var(--eq-line)',
                          }}
                        >
                          {gpuRun0 ? (
                            <>
                              <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 10.5, fontWeight: 600, color: '#0066ff' }}>
                                <span>Rodando (via {gpuRun0.requested_by})</span>
                                <span className="mono">{gpuRun0.steps_taken}/{gpuRun0.max_steps} · {gpuRun0.elapsed_secs}s</span>
                              </div>
                              <div style={{ fontSize: 11.5, fontWeight: 600, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', marginTop: 1 }}>
                                {gpuRun0.title}
                              </div>
                              <div style={{ fontSize: 10.5, color: 'var(--eq-ink-3)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                                {gpuRun0.last_step_pt}
                              </div>
                            </>
                          ) : gpu?.active_economy?.running_shadow ? (
                            <>
                              <div style={{ fontSize: 10.5, fontWeight: 600, color: '#15803d', display: 'flex', alignItems: 'center', gap: 4 }}>
                                <Zap size={10} /> Economia Ativa · Shadow Copilot ($0)
                              </div>
                              <div style={{ fontSize: 11, color: 'var(--eq-ink-2)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', marginTop: 2 }}>
                                {gpu.active_economy.current_action_pt || 'Analisando diff ativo…'}
                              </div>
                            </>
                          ) : gpu?.arena_running ? (
                            <>
                              <div style={{ fontSize: 10.5, fontWeight: 600, color: '#b45309' }}>
                                Benchmark Arena em andamento ({gpu.arena_percent}%)
                              </div>
                              <div style={{ fontSize: 11, color: 'var(--eq-ink-2)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', marginTop: 1 }}>
                                {gpu.arena_status_pt}
                              </div>
                            </>
                          ) : gpu?.active_economy?.recent_shadows?.[0] ? (
                            <>
                              <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 10.5, color: '#15803d', fontWeight: 600 }}>
                                <span>⚡ {gpu.active_economy.recent_shadows[0].kind_label_pt || 'Shadow'} ({gpu.active_economy.recent_shadows[0].project})</span>
                                <span>~{fmtTokens(gpu.active_economy.recent_shadows[0].tokens_saved)} tok</span>
                              </div>
                              <div style={{ fontSize: 11, color: 'var(--eq-ink-2)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', marginTop: 1 }}>
                                {gpu.active_economy.recent_shadows[0].summary_pt}
                              </div>
                            </>
                          ) : gpu?.active_economy?.last_solicitation_pt ? (
                            <>
                              <div style={{ fontSize: 10.5, fontWeight: 600, color: 'var(--eq-green)' }}>
                                ⚡ {gpu.active_economy.last_solicitation_pt}
                              </div>
                                <div style={{ fontSize: 10.5, color: 'var(--eq-ink-3)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', marginTop: 1 }}>
                                  {gpuLast
                                    ? t(`Última entrega: ${gpuLast.title}`, `Last delivery: ${gpuLast.title}`)
                                    : t('Aguardando 1 fatia das IAs ativas…', 'Waiting for 1 slice from active AIs…')}
                                </div>
                              </>
                            ) : gpuLast ? (
                              <>
                                <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 10.5, color: 'var(--eq-ink-3)' }}>
                                  <span>{t(`Última (${gpuLast.requested_by})`, `Last (${gpuLast.requested_by})`)}</span>
                                  <span>{Number(gpuLast.duration_secs).toFixed(1)}s · {gpuLast.finished_label}</span>
                                </div>
                                <div style={{ fontSize: 11.5, fontWeight: 500, color: 'var(--eq-ink-2)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', marginTop: 1 }}>
                                  {gpuLast.title}
                                </div>
                              </>
                            ) : (
                              <div style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>
                                {t(`Pronta para offload gratuito ($0) · máx. ${gpu?.max_concurrent ?? 1}/vez`, `Ready for free offload ($0) · max ${gpu?.max_concurrent ?? 1}/at a time`)}
                              </div>
                            )}
                          </div>

                        {/* Live FIFO Queue Strip */}
                        <div style={{ display: 'flex', flexDirection: 'column', gap: 3 }}>
                          <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 10, fontWeight: 600, color: 'var(--eq-ink-3)', textTransform: 'uppercase', letterSpacing: '0.03em' }}>
                            <span>{t(`Fila FIFO (${gpuQueued.length})`, `FIFO Queue (${gpuQueued.length})`)}</span>
                            <span>{t(`máx. ${gpu?.max_concurrent ?? 1} por vez`, `max ${gpu?.max_concurrent ?? 1} at a time`)}</span>
                          </div>
                          {gpuQueued.length > 0 ? (
                            gpuQueued.slice(0, 2).map((q) => (
                              <div
                                key={q.id}
                                style={{
                                  display: 'flex',
                                  alignItems: 'center',
                                  justifyContent: 'space-between',
                                  gap: 6,
                                  fontSize: 10.5,
                                  padding: '2px 6px',
                                  borderRadius: 6,
                                  background: 'rgba(217, 119, 6, 0.08)',
                                  color: 'var(--eq-ink)',
                                }}
                              >
                                <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                                  <strong>#{q.position}</strong> {q.title}
                                </span>
                                <span style={{ color: 'var(--eq-ink-3)', flexShrink: 0 }}>{q.requested_by}</span>
                              </div>
                            ))
                          ) : (
                            <div style={{ fontSize: 10.5, color: 'var(--eq-ink-3)' }}>
                              {t('Vazia · clique para ver fila & entregas recentes', 'Empty · click to inspect queue & recent deliveries')}
                            </div>
                          )}
                        </div>
                      </div>

                      {/* RIGHT BOTTOM: Live Notas .md & Shared Brain */}
                      <div
                        className="st-node-card"
                        style={{
                          position: 'absolute',
                          left: 584,
                          top: 252,
                          width: 270,
                          height: 104,
                          padding: '11px 13px',
                          display: 'flex',
                          flexDirection: 'column',
                          justifyContent: 'space-between',
                        }}
                        onClick={openNotesDrawer}
                      >
                        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
                          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontWeight: 600, fontSize: 12.5 }}>
                            <FileText size={13} /> {t('Notas .md & Memória', 'Notes .md & Memory')}
                          </span>
                          <span className="eq-pill gray" style={{ fontSize: 10, padding: '1px 6px' }}>
                            {hub?.notes_count ?? 0} .md
                          </span>
                        </div>
                        <div style={{ fontSize: 11.5, color: 'var(--eq-ink-2)' }}>
                          {hub
                            ? t(`${hub.memories_count} memórias no cérebro · ${hub.leases_count} arquivo(s) protegidos`, `${hub.memories_count} shared memories · ${hub.leases_count} file(s) locked`)
                            : t('Contexto vivo em disco', 'Live context on disk')}
                        </div>
                        <div style={{ fontSize: 10.5, color: 'var(--eq-ink-3)' }}>
                          {t('Clique para abrir e editar notas Markdown compartilhadas', 'Click to open and edit shared Markdown notes')}
                        </div>
                      </div>
                      </div>
                    </>
                  );
                })()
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
                    <div className="st-row-title">{t('Arquivos em uso', 'Files in use')} ({orch?.leases.length ?? 0})</div>
                    <div className="st-row-sub">{t('Impede duas IAs de editarem o mesmo arquivo juntas.', 'Prevents two AIs from editing the same file simultaneously.')}</div>
                  </div>
                </div>
                <button className="eq-btn soft sm" onClick={() => setLeaseModal(true)}>
                  {t('+ Reservar', '+ Lock')}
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
                    {t('Liberar', 'Release')}
                  </button>
                </div>
              ))}
            </div>

            <div className="st-panel">
              <div className="st-row">
                <div className="st-row-left">
                  <div className="st-row-icon"><Mail size={14} /></div>
                  <div>
                    <div className="st-row-title">{t('Recados entre IAs', 'Cross-AI messages')} ({orch?.messages.length ?? 0})</div>
                    <div className="st-row-sub">{t('Avisos entregues automaticamente no início de cada sessão.', 'Notes delivered automatically at the start of each AI session.')}</div>
                  </div>
                </div>
                <button className="eq-btn soft sm" onClick={() => setMsgModal(true)}>
                  {t('+ Recado', '+ Note')}
                </button>
              </div>
              {orch?.messages.slice(0, 4).map((m) => {
                const isLong = m.body.length > 140;
                const isExpanded = Boolean(expandedMsgs[m.id]);
                return (
                  <div key={m.id} className="st-row">
                    <div style={{ minWidth: 0, flex: 1 }}>
                      <div style={{ fontSize: 13, fontWeight: 500 }}>
                        {m.subject}{' '}
                        <span style={{ color: 'var(--eq-ink-3)', fontSize: 11.5 }}>
                          ({m.from_provider} → {m.to_provider})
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
                          {isExpanded ? t('Recolher', 'Show less') : t('Expandir recado', 'Show more')}
                        </button>
                      )}
                    </div>
                    {m.status === 'unread' && (
                      <button
                        className="eq-btn ghost sm"
                        onClick={async () => {
                          await api.orchestratorMessageAck(m.id);
                          await loadAll();
                        }}
                      >
                        {t('Lido', 'Read')}
                      </button>
                    )}
                  </div>
                );
              })}
            </div>
          </div>
        </>
      )}

      {/* SUB 1.5: MASTER CROSS-PROVIDER RELAY & WATCHDOG (Loaded lazily on demand so Map stays <=2 requests!) */}
      {sub === 'relay' && (
        <MasterRelayPanel
          refreshTick={refreshTick}
          defaultRepos={Array.from(
            new Map(
              (topology?.providers ?? [])
                .flatMap((p) => p.sessions)
                .filter((s) => s.repo_path)
                .map((s) => [s.repo_path!, { name: s.project, path: s.repo_path! }])
            ).values()
          )}
          onToast={onToast}
        />
      )}

      {/* SUB 2: ROUTINES (Clean hairline rows) */}
      {sub === 'routines' && (
        <div className="st-panel">
          <div className="st-row">
            <div className="st-row-left">
              <div>
                <div className="st-row-title">{t('Rotinas agendadas', 'Scheduled routines')}</div>
                <div className="st-row-sub">
                  {t(
                    'Automações rodando por script ou GPU local antes de acionar modelos pagos.',
                    'Automations running via scripts or local GPU before invoking paid models.'
                  )}
                </div>
              </div>
            </div>
            <button
              className="eq-btn soft sm"
              onClick={async () => {
                const res = await api.tasksImport();
                onToast(
                  t(
                    `${res.imported} rotina(s) importada(s) do Claude/Codex.`,
                    `${res.imported} routine(s) imported from Claude/Codex.`
                  )
                );
                await loadAll();
              }}
            >
              {t('Importar do Claude/Codex', 'Import from Claude/Codex')}
            </button>
          </div>
          {tasks.length === 0 ? (
            <div className="eq-empty">{t('Nenhuma rotina cadastrada ainda.', 'No scheduled routines yet.')}</div>
          ) : (
            tasks.map((task) => (
              <div key={task.id} className="st-row">
                <div className="st-row-left">
                  <button
                    className={`eq-switch ${task.enabled ? 'on' : ''}`}
                    aria-label={t(`Alternar ${task.name}`, `Toggle ${task.name}`)}
                    onClick={async () => {
                      await api.taskToggle(task.id, !task.enabled);
                      await loadAll();
                    }}
                  />
                  <div style={{ minWidth: 0 }}>
                    <div className="st-row-title">{task.name}</div>
                    <div className="st-row-sub">
                      {fmtCronHuman(task.schedule, locale)} · {task.provider}
                      {task.last_status ? ` · ${t('último', 'last')}: ${task.last_status}` : ''}
                    </div>
                  </div>
                </div>
                <button
                  className="eq-btn soft sm"
                  onClick={async () => {
                    await api.taskRun(task.id);
                    onToast(t(`Rotina "${task.name}" iniciada.`, `Routine "${task.name}" started.`));
                    await loadAll();
                  }}
                >
                  <Play size={12} /> {t('Rodar', 'Run')}
                </button>
              </div>
            ))
          )}
        </div>
      )}

      {/* SUB 3: EXECUTION HISTORY + VERIFICATION CERTIFICATE & DIFF DRAWER */}
      {sub === 'runs' && (
        <div className="st-panel">
          {workOrders.length === 0 ? (
            <div className="eq-empty">{t('Nenhuma execução registrada ainda.', 'No runs recorded yet.')}</div>
          ) : (
            workOrders.slice(0, 30).map((wo) => {
              const certState =
                wo.status === 'applied'
                  ? { label: t('Aplicado', 'Applied'), tone: 'blue' }
                  : wo.status === 'succeeded' && wo.verify_passed === true && (!wo.use_worktree || Boolean(wo.verified_patch_sha256))
                    ? { label: t('Certificado · Pronto', 'Certified · Ready'), tone: 'green' }
                    : wo.status === 'succeeded' && wo.use_worktree && !wo.verified_patch_sha256
                      ? { label: t('Sem certificado', 'Missing cert'), tone: 'amber' }
                      : wo.status === 'running' || wo.status === 'queued'
                        ? { label: wo.status === 'running' ? t('Rodando', 'Running') : t('Na fila', 'Queued'), tone: 'blue' }
                        : { label: t('Bloqueado / Falhou', 'Blocked / Failed'), tone: 'red' };
              return (
                <div
                  key={wo.id}
                  className="st-row clickable"
                  role="button"
                  tabIndex={0}
                  onClick={() => setSelectedWo(wo)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' || e.key === ' ') {
                      e.preventDefault();
                      setSelectedWo(wo);
                    }
                  }}
                >
                  <div style={{ minWidth: 0, flex: 1 }}>
                    <div className="st-row-title">{wo.title}</div>
                    <div className="st-row-sub">
                      {wo.assigned_engine}
                      {wo.local_model ? ` · ${wo.local_model}` : ''}
                      {' · '}
                      {wo.use_worktree ? t('Worktree isolada', 'Isolated worktree') : t('In-place', 'In-place')}
                      {' · '}
                      {fmtTime(wo.created_at)}
                      {wo.diff_lines_added + wo.diff_lines_removed > 0
                        ? ` · +${wo.diff_lines_added}/-${wo.diff_lines_removed}`
                        : ''}
                      {wo.frontier_tokens_saved > 0
                        ? ` · ~${fmtTokens(wo.frontier_tokens_saved)} ${t('tok poupados', 'tok saved')}`
                        : ''}
                    </div>
                  </div>
                  <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexShrink: 0 }}>
                    <span className={`eq-pill ${certState.tone}`}>
                      <ShieldCheck size={11} /> {certState.label}
                    </span>
                  </div>
                </div>
              );
            })
          )}
        </div>
      )}

      {/* DRAWER: Work Order Verification Certificate & Unified Diff Inspector */}
      <Overlay
        open={Boolean(selectedWo)}
        onClose={() => setSelectedWo(null)}
        variant="drawer"
        ariaLabel={selectedWo ? `${t('Execução', 'Run')}: ${selectedWo.title}` : t('Detalhes da execução', 'Run details')}
      >
        {selectedWo && (() => {
          const isCertified =
            selectedWo.status === 'succeeded' &&
            selectedWo.verify_passed === true &&
            (!selectedWo.use_worktree || Boolean(selectedWo.verified_patch_sha256));
          const isApplied = selectedWo.status === 'applied';
          const certTone = isApplied ? 'blue' : isCertified ? 'green' : selectedWo.status === 'succeeded' ? 'amber' : 'red';
          const certTitle = isApplied
            ? t('Patch aplicado com segurança', 'Patch applied cleanly')
            : isCertified
              ? t('Verificado — pronto para aplicar', 'Verified — ready to apply')
              : selectedWo.status === 'succeeded'
                ? t('Reverificação necessária antes de aplicar', 'Reverification required before applying')
                : t('Aplicação bloqueada — execução falhou ou não verificada', 'Application blocked — run failed or unverified');
          const diffLines = (selectedWo.git_diff || '').split('\n');
          return (
            <>
              <div className="st-drawer-head">
                <div style={{ minWidth: 0 }}>
                  <h3 className="st-drawer-title" style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                    {selectedWo.title}
                  </h3>
                  <div className="mono" style={{ fontSize: 11.5, color: 'var(--eq-ink-3)', marginTop: 2 }}>
                    {selectedWo.id} · {selectedWo.assigned_engine}
                    {selectedWo.local_model ? ` (${selectedWo.local_model})` : ''} · {(selectedWo.duration_ms / 1000).toFixed(1)}s
                  </div>
                </div>
                <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setSelectedWo(null)}>
                  <X size={14} />
                </button>
              </div>
              <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
                {/* Verification Certificate Card */}
                <div
                  className="st-panel-pad"
                  style={{
                    borderLeft: `3px solid var(--eq-${certTone === 'blue' ? 'blue' : certTone === 'green' ? 'green' : certTone === 'amber' ? 'amber' : 'red'})`,
                    display: 'flex',
                    flexDirection: 'column',
                    gap: 8,
                  }}
                >
                  <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
                    <span className={`eq-pill ${certTone}`}>
                      <ShieldCheck size={12} /> {certTitle}
                    </span>
                    <span className="eq-pill gray">
                      {selectedWo.use_worktree ? t('Worktree isolada', 'Isolated worktree') : t('In-place', 'In-place')}
                    </span>
                  </div>
                  <div className="mono" style={{ fontSize: 11.5, color: 'var(--eq-ink-2)', display: 'flex', gap: 12, flexWrap: 'wrap' }}>
                    <span>
                      {t('Verificação', 'Verify')}:{' '}
                      {selectedWo.verify_passed === true ? 'PASS' : selectedWo.verify_passed === false ? 'FAIL' : 'N/A'}
                    </span>
                    <span>
                      SHA-256: {selectedWo.verified_patch_sha256 ? selectedWo.verified_patch_sha256.slice(0, 12) : '—'}
                    </span>
                    <span>
                      Diff: +{selectedWo.diff_lines_added} / -{selectedWo.diff_lines_removed}
                    </span>
                    {selectedWo.frontier_tokens_saved > 0 && (
                      <span style={{ color: 'var(--eq-green)' }}>
                        ~{fmtTokens(selectedWo.frontier_tokens_saved)} {t('tok poupados', 'tok saved')}
                      </span>
                    )}
                  </div>
                  {selectedWo.error && (
                    <div style={{ fontSize: 12.5, color: 'var(--eq-red)', background: 'var(--eq-red-bg)', padding: '8px 10px', borderRadius: 8 }}>
                      {selectedWo.error}
                    </div>
                  )}
                  <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap', marginTop: 2 }}>
                    {isCertified && selectedWo.use_worktree && (
                      <button
                        className="eq-btn primary sm"
                        disabled={woBusy === 'apply'}
                        onClick={async () => {
                          setWoBusy('apply');
                          try {
                            const updated = await api.workOrderApply(selectedWo.id);
                            setSelectedWo(updated);
                            setWorkOrders((prev) => prev.map((w) => (w.id === updated.id ? updated : w)));
                            onToast(t('Patch aplicado com segurança no repositório!', 'Patch applied cleanly to repository!'));
                            onRefresh();
                          } catch (err) {
                            onToast(err instanceof Error ? err.message : t('Falha ao aplicar patch.', 'Failed to apply patch.'));
                          } finally {
                            setWoBusy(null);
                          }
                        }}
                      >
                        <Check size={12} /> {woBusy === 'apply' ? t('Aplicando…', 'Applying…') : t('Aplicar patch', 'Apply patch')}
                      </button>
                    )}
                    {!isApplied && (
                      <button
                        className="eq-btn soft sm"
                        disabled={woBusy === 'esc'}
                        onClick={async () => {
                          setWoBusy('esc');
                          try {
                            const target = selectedWo.escalate_to || 'claude';
                            const updated = await api.workOrderEscalate(selectedWo.id, target);
                            setSelectedWo(updated);
                            setWorkOrders((prev) => prev.map((w) => (w.id === updated.id ? updated : w)));
                            onToast(t(`Escalonado para ${target}.`, `Escalated to ${target}.`));
                            onRefresh();
                          } catch (err) {
                            onToast(err instanceof Error ? err.message : t('Falha ao escalonar execução.', 'Failed to escalate run.'));
                          } finally {
                            setWoBusy(null);
                          }
                        }}
                      >
                        <Sparkles size={12} /> {woBusy === 'esc' ? t('Escalonando…', 'Escalating…') : t('Escalonar p/ frontier', 'Escalate to frontier')}
                      </button>
                    )}
                  </div>
                </div>

                {/* Summary */}
                {selectedWo.summary && (
                  <div className="st-panel-pad">
                    <div className="st-section-label" style={{ marginBottom: 6 }}>{t('Resumo da entrega', 'Delivery summary')}</div>
                    <div style={{ fontSize: 13, color: 'var(--eq-ink-2)', whiteSpace: 'pre-wrap', lineHeight: 1.5 }}>
                      {selectedWo.summary}
                    </div>
                  </div>
                )}

                {/* Unified Diff Preview */}
                <div>
                  <div className="st-section-label" style={{ marginBottom: 6 }}>
                    {t('Diff unificado', 'Unified diff')} ({selectedWo.repo_path})
                  </div>
                  {selectedWo.git_diff && selectedWo.git_diff.trim().length > 0 ? (
                    <pre className="eq-code-box" style={{ maxHeight: 340, fontSize: 11.5, lineHeight: 1.48 }}>
                      {diffLines.slice(0, 320).map((ln, idx) => {
                        const color = ln.startsWith('+') && !ln.startsWith('+++')
                          ? 'var(--eq-green)'
                          : ln.startsWith('-') && !ln.startsWith('---')
                            ? 'var(--eq-red)'
                            : ln.startsWith('@@')
                              ? 'var(--eq-blue)'
                              : undefined;
                        return (
                          <div key={idx} style={{ color }}>
                            {ln}
                          </div>
                        );
                      })}
                      {diffLines.length > 320 && (
                        <div style={{ color: 'var(--eq-ink-3)', marginTop: 6 }}>
                          {t(`… +${diffLines.length - 320} linhas omitidas no preview`, `… +${diffLines.length - 320} lines omitted in preview`)}
                        </div>
                      )}
                    </pre>
                  ) : (
                    <div className="eq-empty">{t('Nenhum diff salvo para esta execução.', 'No diff stored for this run.')}</div>
                  )}
                </div>

                {/* Verification Output */}
                {selectedWo.verify_output && (
                  <div>
                    <div className="st-section-label" style={{ marginBottom: 6 }}>
                      {t('Saída da verificação', 'Verification output')}
                      {selectedWo.verify_cmd ? ` (${selectedWo.verify_cmd})` : ''}
                    </div>
                    <pre className="eq-code-box" style={{ maxHeight: 200, fontSize: 11.5 }}>
                      {selectedWo.verify_output}
                    </pre>
                  </div>
                )}
              </div>
            </>
          );
        })()}
      </Overlay>

      {/* MODAL: PARTITURAS (Reusable Squad Blueprints) */}
      <Overlay
        open={partiturasOpen}
        onClose={() => setPartiturasOpen(false)}
        variant="modal-wide"
        ariaLabel={t('Partituras de Missão', 'Mission Templates')}
        style={{ height: 'auto' }}
      >
            <div className="st-drawer-head">
              <div>
                <h3 className="st-drawer-title">{t('Partituras de Missão', 'Mission Templates')}</h3>
                <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                  {t('Squads prontos de múltiplas IAs reutilizáveis em 1 clique.', 'Ready-to-run multi-AI squads launched in 1 click.')}
                </div>
              </div>
              <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setPartiturasOpen(false)}>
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
                        borderColor: chosen ? 'var(--eq-ink-1)' : 'var(--eq-line-strong)',
                        background: chosen ? 'var(--eq-subtle)' : 'var(--eq-card)',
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
                    {t(`Iniciar "${selectedTpl.name}"`, `Launch "${selectedTpl.name}"`)}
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
                      <Sparkles size={13} /> {busy === 'tpl' ? t('Montando…', 'Building…') : t('Abrir no canvas', 'Open on canvas')}
                    </button>
                  </div>
                </form>
              )}
            </div>
      </Overlay>

      {/* MODAL: New Custom Mission (GPU Planner) */}
      <Overlay
        open={newMissionOpen}
        onClose={() => setNewMissionOpen(false)}
        variant="modal"
        ariaLabel={t('Nova missão', 'New mission')}
      >
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">{t('Nova missão (planejada pela GPU local)', 'New mission (planned on local GPU)')}</h3>
              <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setNewMissionOpen(false)}>
                <X size={14} />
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
                placeholder={t('Descreva o que precisa ser entregue — o Equinox divide em etapas entre Claude, Codex e GPU local.', 'Describe what needs to ship — Equinox splits steps across Claude, Codex, and your local GPU.')}
                value={mObj}
                onChange={(e) => setMObj(e.target.value)}
                required
              />
              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                <button type="button" className="eq-btn soft" onClick={() => setNewMissionOpen(false)}>
                  {t('Cancelar', 'Cancel')}
                </button>
                <button type="submit" className="eq-btn primary" disabled={busy === 'plan'}>
                  <Sparkles size={13} /> {busy === 'plan' ? t('Quebrando etapas…', 'Planning steps…') : t('Criar grafo (⌘↵)', 'Create graph (⌘↵)')}
                </button>
              </div>
            </form>
      </Overlay>

      {/* MODAL: Reserve File Lease */}
      <Overlay
        open={leaseModal}
        onClose={() => setLeaseModal(false)}
        variant="modal"
        ariaLabel={t('Reservar arquivos', 'Lock files')}
      >
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">{t('Reservar arquivos', 'Lock files')}</h3>
              <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setLeaseModal(false)}><X size={14} /></button>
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
                <input className="eq-input mono" placeholder={t('Pasta do repo', 'Repo path')} value={lRepo} onChange={(e) => setLRepo(e.target.value)} required />
                <select className="eq-input" aria-label={t('Provedor', 'Provider')} value={lProvider} onChange={(e) => setLProvider(e.target.value)}>
                  <option value="claude">Claude</option>
                  <option value="codex">Codex</option>
                  <option value="gemini">Antigravity</option>
                  <option value="local">{t('GPU Local', 'Local GPU')}</option>
                </select>
              </div>
              <input
                className="eq-input mono"
                placeholder={t('Arquivos separados por vírgula (ex: src/api.rs, web/src/App.tsx)', 'Comma-separated paths/globs (e.g. src/api.rs, web/src/App.tsx)')}
                value={lFiles}
                onChange={(e) => setLFiles(e.target.value)}
                required
              />
              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                <button type="button" className="eq-btn soft" onClick={() => setLeaseModal(false)}>{t('Cancelar', 'Cancel')}</button>
                <button type="submit" className="eq-btn primary" disabled={busy === 'lease'}>{t('Reservar (⌘↵)', 'Lock (⌘↵)')}</button>
              </div>
            </form>
      </Overlay>

      {/* MODAL: Send AI Inbox Message */}
      <Overlay
        open={msgModal}
        onClose={() => setMsgModal(false)}
        variant="modal"
        ariaLabel={t('Novo recado entre IAs', 'New cross-AI note')}
      >
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">{t('Novo recado entre IAs', 'New cross-AI note')}</h3>
              <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setMsgModal(false)}><X size={14} /></button>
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
                <select className="eq-input" aria-label={t('Remetente', 'From')} value={msgFrom} onChange={(e) => setMsgFrom(e.target.value)}>
                  <option value="claude">{t('De: Claude', 'From: Claude')}</option>
                  <option value="codex">{t('De: Codex', 'From: Codex')}</option>
                  <option value="gemini">{t('De: Antigravity', 'From: Antigravity')}</option>
                  <option value="user">{t('De: Você', 'From: You')}</option>
                </select>
                <select className="eq-input" aria-label={t('Destinatário', 'To')} value={msgTo} onChange={(e) => setMsgTo(e.target.value)}>
                  <option value="codex">{t('Para: Codex', 'To: Codex')}</option>
                  <option value="claude">{t('Para: Claude', 'To: Claude')}</option>
                  <option value="gemini">{t('Para: Antigravity', 'To: Antigravity')}</option>
                  <option value="all">{t('Para: Todas', 'To: All AIs')}</option>
                </select>
              </div>
              <input className="eq-input" placeholder={t('Assunto', 'Subject')} value={msgSubj} onChange={(e) => setMsgSubj(e.target.value)} required />
              <textarea className="eq-textarea" placeholder={t('Instrução, contrato ou aviso para a outra IA...', 'Instruction, contract, or note for the receiving AI...')} value={msgBody} onChange={(e) => setMsgBody(e.target.value)} required />
              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                <button type="button" className="eq-btn soft" onClick={() => setMsgModal(false)}>{t('Cancelar', 'Cancel')}</button>
                <button type="submit" className="eq-btn primary" disabled={busy === 'msg'}>{t('Enviar (⌘↵)', 'Send (⌘↵)')}</button>
              </div>
            </form>
      </Overlay>

      {/* SLIDE-OVER DRAWER: Connected Project Markdown Notes (.md on disk) */}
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
                  {t('Arquivos Markdown reais em disco legíveis por todas as suas IAs.', 'Real Markdown files on disk readable by all your AIs.')}
                </div>
              </div>
              <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setNotesDrawer(false)}><X size={14} /></button>
            </div>
            <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              <div style={{ display: 'flex', gap: 8 }}>
                <input
                  className="eq-input mono"
                  placeholder={t('Pasta do repo (vazio = global ~/.equinox/notes)', 'Repo path (blank = global ~/.equinox/notes)')}
                  value={notesRepo}
                  onChange={(e) => setNotesRepo(e.target.value)}
                />
                <button className="eq-btn soft" onClick={() => loadNotes(notesRepo)}>{t('Abrir', 'Open')}</button>
              </div>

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
                      }}
                      onKeyDown={(e) => {
                        if (e.key === 'Enter' || e.key === ' ') {
                          e.preventDefault();
                          setEditNoteName(n.name.replace(/\.md$/, ''));
                          setEditNoteContent(n.content);
                        }
                      }}
                    >
                      <div style={{ minWidth: 0 }}>
                        <div className="mono" style={{ fontSize: 13, fontWeight: 600 }}>{n.name}</div>
                        <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                          {n.content.slice(0, 80) || t('(vazia)', '(empty)')}
                        </div>
                      </div>
                      <button
                        className="st-icon-btn"
                        aria-label={t('Excluir nota', 'Delete note')}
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
                <div className="st-section-label">{t('Editor Markdown', 'Markdown Editor')}</div>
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
                  placeholder={t('# Decisões do projeto\n- Contrato da API\n- Pendências para o Codex...', '# Project decisions\n- API contract\n- Next steps for Codex...')}
                  value={editNoteContent}
                  onChange={(e) => setEditNoteContent(e.target.value)}
                />
                <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
                  <button className="eq-btn primary sm" type="submit" disabled={busy === 'note'}>
                    <Check size={13} /> {t('Salvar .md em disco', 'Save .md to disk')}
                  </button>
                </div>
              </form>
            </div>
      </Overlay>

      {/* SLIDE-OVER DRAWER: Mission Node Inspector */}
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
                  {t('Motor:', 'Engine:')} {ENGINE_META[selectedNode.assigned_engine]?.label ?? selectedNode.assigned_engine} ·{' '}
                  {statusLabel(selectedNode.status, isEn)}
                </div>
              </div>
              <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setSelectedNode(null)}><X size={14} /></button>
            </div>
            <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              <div className="st-panel-pad">
                <div className="st-section-label" style={{ marginBottom: 6 }}>{t('Instrução da etapa', 'Step specification')}</div>
                <div style={{ fontSize: 13.5, whiteSpace: 'pre-wrap' }}>{selectedNode.spec}</div>
              </div>
              {selectedNode.output_summary && (
                <div className="st-panel-pad">
                  <div className="st-section-label" style={{ marginBottom: 6 }}>{t('Resultado', 'Output')}</div>
                  <pre className="eq-code-box">{selectedNode.output_summary}</pre>
                </div>
              )}
            </div>
          </>
        )}
      </Overlay>

      {/* SLIDE-OVER DRAWER: Live Frontier AI Node Inspector */}
      <Overlay
        open={Boolean(inspectedProviderObj)}
        onClose={() => setInspectedProvider(null)}
        variant="drawer"
        ariaLabel={inspectedProviderObj ? `${inspectedProviderObj.label} — ${t('Trabalho ao vivo', 'Live activity')}` : t('Provedor', 'Provider')}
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
                  {inspectedProviderObj.label} — {t('Trabalho ao vivo', 'Live activity')}
                </h3>
                <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                  {inspectedProviderObj.active_count > 0
                    ? t(`${inspectedProviderObj.active_count} sessão(ões) ativa(s)`, `${inspectedProviderObj.active_count} active session(s)`)
                    : t('Nenhuma sessão rodando agora', 'No running sessions right now')}
                  {inspectedProviderObj.owns_local_job ? t(' · Usando GPU Local agora', ' · Using Local GPU now') : ''}
                </div>
              </div>
              <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setInspectedProvider(null)}>
                <X size={14} />
              </button>
            </div>
            <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              {/* Live Plan, Tokens, Cost-Benefit & Weekly Quota Card */}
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
                      <div style={{ fontSize: 10.5, color: 'var(--eq-ink-3)' }}>{t('Plano mensal', 'Monthly plan')}</div>
                      <div style={{ fontWeight: 600 }}>
                        {planUsd > 0 ? `${fmtMoney(planUsd, cur, fx, { decimals: 0 })}${t('/mês', '/mo')}` : t('Grátis', 'Free')}
                      </div>
                    </div>
                    <div>
                      <div style={{ fontSize: 10.5, color: 'var(--eq-ink-3)' }}>{t('Tokens usados (30d)', 'Tokens used (30d)')}</div>
                      <div style={{ fontWeight: 600 }}>
                        {fmtTokens(inspectedProviderObj.tokens_30d ?? 0)} tok
                      </div>
                    </div>
                    <div>
                      <div style={{ fontSize: 10.5, color: 'var(--eq-ink-3)' }}>{t('Custo-benefício', 'Cost efficiency')}</div>
                      <div style={{ fontWeight: 600, color: roi >= 2 ? '#15803d' : roi >= 0.85 ? 'var(--eq-ink)' : '#b45309' }}>
                        {planUsd > 0 ? `${roi.toFixed(1)}× (${t(inspectedProviderObj.value_verdict_pt || 'ROI', 'ROI')})` : t('Grátis', 'Free')}
                      </div>
                    </div>
                    <div>
                      <div style={{ fontSize: 10.5, color: 'var(--eq-ink-3)' }}>{t('Semana & Autonomia', 'Weekly & Autonomy')}</div>
                      <div style={{ fontWeight: 600 }}>
                        {inspectedProviderObj.weekly_used_pct ?? 0}% {t('sem.', 'wk')} · Reset {inspectedProviderObj.reset_day_label_pt || '—'} · L{inspectedProviderObj.adaptive_level ?? 1}
                      </div>
                    </div>
                  </div>
                );
              })()}

              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                <button
                  className="eq-btn soft sm"
                  onClick={() => {
                    setMsgTo(inspectedProviderObj.provider);
                    setInspectedProvider(null);
                    setMsgModal(true);
                  }}
                >
                  <Mail size={12} /> {t(`Enviar recado para ${inspectedProviderObj.label}`, `Message ${inspectedProviderObj.label}`)}
                </button>
              </div>

              {inspectedProviderObj.sessions.length === 0 ? (
                <div className="eq-empty">
                  {t(`Nenhuma sessão recente detectada para ${inspectedProviderObj.label}.`, `No recent sessions detected for ${inspectedProviderObj.label}.`)}
                </div>
              ) : (
                <div className="st-panel">
                  {inspectedProviderObj.sessions.map((s) => (
                    <div key={s.id} className="st-row" style={{ alignItems: 'flex-start', gap: 10 }}>
                      <div style={{ flex: 1, minWidth: 0 }}>
                        <div className="st-row-title" style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                          <span>{s.project}</span>
                          <span
                            className={`eq-pill ${
                              s.state === 'working'
                                ? 'blue'
                                : s.state === 'needs_attention'
                                  ? 'amber'
                                  : 'gray'
                            }`}
                            style={{ fontSize: 10 }}
                          >
                            {s.state === 'working'
                              ? t('Trabalhando', 'Working')
                              : s.state === 'needs_attention'
                                ? t('Aguardando você', 'Waiting on you')
                                : t('Em pausa', 'Idle')}
                          </span>
                          {s.dirty_files_count > 0 && (
                            <span className="eq-pill gray" style={{ fontSize: 10 }}>
                              {s.dirty_files_count} {t('arq. abertos', 'open files')}
                            </span>
                          )}
                        </div>
                        <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', marginTop: 3, lineHeight: 1.4 }}>
                          {s.activity_pt}
                        </div>
                        <div style={{ fontSize: 11, color: 'var(--eq-ink-3)', marginTop: 4, display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                          <span>{s.last_active_label}</span>
                          {s.git_branch && <span className="mono">· {s.git_branch}</span>}
                          {s.billable_tokens > 0 && <span>· {fmtTokens(s.billable_tokens)} tok</span>}
                          {s.repo_path && <span className="mono" style={{ opacity: 0.75 }}>{s.repo_path}</span>}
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

      {/* SLIDE-OVER DRAWER: Live Local GPU Queue & Execution Inspector */}
      <Overlay
        open={Boolean(gpuInspectorOpen && topology?.local_gpu)}
        onClose={() => setGpuInspectorOpen(false)}
        variant="drawer"
        ariaLabel={t('GPU Local — Execução & Fila FIFO', 'Local GPU — Execution & FIFO Queue')}
      >
        {topology?.local_gpu && (
          <>
            <div className="st-drawer-head">
              <div>
                <h3 className="st-drawer-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                  <Cpu size={15} color="#15803d" />
                  {t('GPU Local — Execução & Fila FIFO', 'Local GPU — Execution & FIFO Queue')}
                </h3>
                <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                  <span className="mono">{topology.local_gpu.model}</span> · {topology.local_gpu.pressure_summary_pt}
                </div>
              </div>
              <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setGpuInspectorOpen(false)}>
                <X size={14} />
              </button>
            </div>
            <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              {/* Hardware Headroom Strip */}
              <div className="st-panel">
                <div className="st-row" style={{ background: 'var(--eq-canvas)' }}>
                  <div style={{ fontSize: 12, color: 'var(--eq-ink-2)' }}>
                    <strong>{t('Capacidade:', 'Capacity:')}</strong> {t(`máx. ${topology.local_gpu.max_concurrent} rodando por vez · ${topology.local_gpu.running_count} ativo(s) · ${topology.local_gpu.queued_count} na fila`, `max ${topology.local_gpu.max_concurrent} concurrent · ${topology.local_gpu.running_count} active · ${topology.local_gpu.queued_count} queued`)}
                  </div>
                  <span className="mono" style={{ fontSize: 11.5, color: 'var(--eq-ink-2)' }}>
                    {topology.local_gpu.vram_free_mb != null
                      ? `${(topology.local_gpu.vram_free_mb / 1024).toFixed(1)}/${((topology.local_gpu.vram_total_mb ?? 0) / 1024).toFixed(0)} GB VRAM`
                      : `${(topology.local_gpu.ram_free_mb / 1024).toFixed(1)} GB ${t('RAM livre', 'free RAM')}`}
                  </span>
                </div>
              </div>

              {/* Economia Ativa Control & Shadow Copilot Feed */}
              {topology.local_gpu.active_economy && (() => {
                const ae = topology.local_gpu.active_economy!;
                return (
                  <div className="st-panel" style={{ padding: 12, display: 'flex', flexDirection: 'column', gap: 10 }}>
                    <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                      <div style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 12.5, fontWeight: 600 }}>
                        <Zap size={13} color="var(--eq-green)" />
                        {t('Economia Ativa & Shadow Copilot', 'Active Economy & Shadow Copilot')}
                      </div>
                      <button
                        className="eq-btn primary sm"
                        disabled={busy === 'ae_trigger' || ae.running_shadow}
                        onClick={async () => {
                          setBusy('ae_trigger');
                          try {
                            const r = await api.activeEconomyTrigger(true);
                            onToast(r.message);
                            await loadTopology(true);
                          } finally {
                            setBusy(null);
                          }
                        }}
                      >
                        <Sparkles size={11} /> {ae.running_shadow ? t('Revisando diff…', 'Reviewing diff…') : t('Pedir trabalho + Shadow', 'Request work + Shadow')}
                      </button>
                    </div>
                    <div style={{ display: 'flex', gap: 14, flexWrap: 'wrap', fontSize: 11.5, color: 'var(--eq-ink-2)' }}>
                      <label style={{ display: 'inline-flex', alignItems: 'center', gap: 5, cursor: 'pointer' }}>
                        <input
                          type="checkbox"
                          checked={ae.enabled}
                          onChange={async (e) => {
                            await api.activeEconomyConfig({ enabled: e.target.checked });
                            await loadTopology(true);
                          }}
                        />
                        {t('Pedir trabalho quando ociosa (hooks + inbox)', 'Request work when idle (hooks + inbox)')}
                      </label>
                      <label style={{ display: 'inline-flex', alignItems: 'center', gap: 5, cursor: 'pointer' }}>
                        <input
                          type="checkbox"
                          checked={ae.shadow_copilot_enabled}
                          onChange={async (e) => {
                            await api.activeEconomyConfig({ shadow_copilot_enabled: e.target.checked });
                            await loadTopology(true);
                          }}
                        />
                        {t('Shadow Pre-Review em git diff ($0)', 'Shadow Pre-Review on git diff ($0)')}
                      </label>
                    </div>
                    <div style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>
                      {t(`${ae.total_offers_sent} oferta(s) enviada(s) · ${ae.total_shadow_runs} Shadow review(s) · ~${fmtTokens(ae.total_tokens_saved)} tok poupados`, `${ae.total_offers_sent} offer(s) sent · ${ae.total_shadow_runs} Shadow review(s) · ~${fmtTokens(ae.total_tokens_saved)} tok saved`)}
                    </div>
                    {ae.active_offers.length > 0 && (
                      <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                        {ae.active_offers.map((o) => (
                          <span key={o.provider} className="eq-pill green" style={{ fontSize: 10.5 }}>
                            ⚡ {o.provider_label} ({o.project} · {o.level_code})
                          </span>
                        ))}
                      </div>
                    )}
                    {ae.recent_shadows.length > 0 && (
                      <div style={{ display: 'flex', flexDirection: 'column', gap: 8, borderTop: '1px solid var(--eq-line)', paddingTop: 8 }}>
                        {ae.recent_shadows.slice(0, 5).map((sh) => (
                          <div key={sh.id} style={{ padding: 9, borderRadius: 8, background: 'var(--eq-canvas)', border: '1px solid var(--eq-line)' }}>
                            <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 6, fontSize: 11.5, fontWeight: 600 }}>
                              <span>
                                {sh.kind_label_pt || 'Shadow'} · {sh.project} → {sh.provider}
                                {sh.target_file ? ` (${sh.target_file.split(/[\\/]/).pop()})` : ''}
                              </span>
                              <span style={{ color: '#15803d', flexShrink: 0 }}>~{fmtTokens(sh.tokens_saved)} tok · {(sh.duration_ms / 1000).toFixed(1)}s</span>
                            </div>
                            <pre
                              style={{
                                margin: '6px 0 0',
                                fontSize: 11,
                                whiteSpace: 'pre-wrap',
                                fontFamily: 'inherit',
                                color: 'var(--eq-ink-2)',
                                lineHeight: 1.45,
                              }}
                            >
                              {sh.findings_md}
                            </pre>
                          </div>
                        ))}
                      </div>
                    )}
                  </div>
                );
              })()}

              {/* Currently Running on GPU */}
              <div>
                <div className="st-section-label" style={{ marginBottom: 6 }}>
                  {t('Rodando agora na GPU', 'Running on GPU now')} ({topology.local_gpu.running_jobs.length + (topology.local_gpu.arena_running ? 1 : 0)})
                </div>
                <div className="st-panel">
                  {topology.local_gpu.arena_running && (
                    <div className="st-row" style={{ background: 'rgba(217, 119, 6, 0.05)' }}>
                      <div style={{ flex: 1 }}>
                        <div className="st-row-title">{t('Benchmark Arena Local', 'Local Arena Benchmark')} ({topology.local_gpu.arena_percent}%)</div>
                        <div className="st-row-sub">{topology.local_gpu.arena_status_pt}</div>
                      </div>
                      <span className="eq-pill amber">Arena</span>
                    </div>
                  )}
                  {topology.local_gpu.running_jobs.length === 0 && !topology.local_gpu.arena_running ? (
                    <div className="eq-empty" style={{ padding: 16 }}>
                      {t('GPU livre agora — pronta para o próximo offload gratuito ($0).', 'GPU idle now — ready for the next free ($0) offload.')}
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
                          {t('Projeto:', 'Project:')} <strong>{job.project}</strong> · {t('pedido por', 'requested by')} <strong>{job.requested_by}</strong> · <span className="mono">{job.id}</span>
                        </div>
                      </div>
                    ))
                  )}
                </div>
              </div>

              {/* FIFO Waiting Queue */}
              <div>
                <div className="st-section-label" style={{ marginBottom: 6 }}>
                  {t('Fila FIFO aguardando', 'FIFO queue waiting')} ({topology.local_gpu.queued_jobs.length})
                </div>
                <div className="st-panel">
                  {topology.local_gpu.queued_jobs.length === 0 ? (
                    <div className="eq-empty" style={{ padding: 16 }}>
                      {t('Nenhum job na fila de espera — política single-flight evita gargalos de RAM/VRAM.', 'No queued jobs — single-flight policy prevents RAM/VRAM contention.')}
                    </div>
                  ) : (
                    topology.local_gpu.queued_jobs.map((q) => (
                      <div key={q.id} className="st-row">
                        <div style={{ minWidth: 0 }}>
                          <div className="st-row-title">
                            <span className="eq-pill amber" style={{ marginRight: 6 }}>#{q.position}</span>
                            {q.title}
                          </div>
                          <div className="st-row-sub">
                            {q.project} · {t('pedido por', 'requested by')} {q.requested_by} · {t(`aguardando há ${q.elapsed_secs}s`, `waiting ${q.elapsed_secs}s`)}
                          </div>
                        </div>
                      </div>
                    ))
                  )}
                </div>
              </div>

              {/* Recent Local GPU Deliveries */}
              {topology.local_gpu.recent_jobs.length > 0 && (
                <div>
                  <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginBottom: 6 }}>
                    <div className="st-section-label">{t('Últimas entregas na GPU local', 'Recent local GPU deliveries')}</div>
                    <button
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
                      const pillCls =
                        r.status === 'failed'
                          ? 'red'
                          : isAuto
                            ? 'blue'
                            : 'green';
                      return (
                        <div key={r.id} className="st-row">
                          <div style={{ minWidth: 0, flex: 1 }}>
                            <div className="st-row-title" style={{ fontSize: 12.5 }}>{r.title}</div>
                            <div className="st-row-sub">
                              {r.project} · via {r.requested_by}
                              {r.duration_secs > 0 ? ` · ${Number(r.duration_secs).toFixed(1)}s` : ''}
                              {r.quality_score > 0 ? ` · ${t('nota', 'score')} ${r.quality_score}/100` : t(' · grátis ($0)', ' · free ($0)')}
                              {` · ${r.finished_label}`}
                              {r.tokens_saved > 0 ? ` · ~${fmtTokens(r.tokens_saved)} tok` : ''}
                            </div>
                          </div>
                          <span className={`eq-pill ${pillCls}`} style={{ fontSize: 10.5 }}>
                            {r.status}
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
    </div>
  );
}
