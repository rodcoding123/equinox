import { useEffect, useState } from 'react';
import {
  ArrowUpRight,
  CheckCircle2,
  Download,
  GitBranch,
  Pencil,
  Play,
  Plus,
  ShieldCheck,
  Trash2,
} from 'lucide-react';
import {
  api,
  DiffAuditReport,
  fmtCronHuman,
  fmtModelName,
  fmtTime,
  fmtTokens,
  QueueStatus,
  ScheduledTask,
  TaskRun,
  WorkOrder,
  WorkOrderStep,
} from '../api';
import { OrchestratorPanel } from '../components/OrchestratorPanel';

interface Props {
  refreshTick: number;
  onRefresh: () => void;
  onToast: (msg: string) => void;
}

const MODE_OPTIONS = [
  { tier: 't0_script', provider: 'script', label: 'Script (Grátis)' },
  { tier: 't1_local', provider: 'local', label: 'IA Local (Grátis)' },
  { tier: 't2_hybrid', provider: 'local', label: 'Automático' },
  { tier: 't3_frontier', provider: 'claude', label: 'Assinatura' },
] as const;

export function TasksHubView({ refreshTick, onRefresh, onToast }: Props) {
  const [section, setSection] = useState<'routines' | 'code' | 'orchestrator'>('routines');
  const [tasks, setTasks] = useState<ScheduledTask[]>([]);
  const [runs, setRuns] = useState<TaskRun[]>([]);
  const [workOrders, setWorkOrders] = useState<WorkOrder[]>([]);
  const [queue, setQueue] = useState<QueueStatus | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [expandedTaskId, setExpandedTaskId] = useState<string | null>(null);
  const [editingTask, setEditingTask] = useState<ScheduledTask | null>(null);
  const [expandedWoId, setExpandedWoId] = useState<string | null>(null);
  const [stepsByWo, setStepsByWo] = useState<Record<string, WorkOrderStep[]>>({});
  const [expandedStepsWoId, setExpandedStepsWoId] = useState<string | null>(null);
  const [auditReviewer, setAuditReviewer] = useState<'local' | 'claude' | 'codex' | 'gemini'>('local');
  const [auditingWoId, setAuditingWoId] = useState<string | null>(null);
  const [auditByWo, setAuditByWo] = useState<Record<string, DiffAuditReport>>({});

  async function toggleSteps(woId: string) {
    if (expandedStepsWoId === woId) {
      setExpandedStepsWoId(null);
      return;
    }
    setExpandedStepsWoId(woId);
    if (!stepsByWo[woId]) {
      const res = await api.workOrderGet(woId);
      setStepsByWo((prev) => ({ ...prev, [woId]: res.steps }));
    }
  }

  // Simple New Routine form
  const [showNewRoutine, setShowNewRoutine] = useState(false);
  const [rName, setRName] = useState('');
  const [rPrompt, setRPrompt] = useState('');
  const [rSchedule, setRSchedule] = useState('0 9 * * *');
  const [rTier, setRTier] = useState('t1_local');

  // Simple New Code Task form
  const [showNewCode, setShowNewCode] = useState(false);
  const [cTitle, setCTitle] = useState('');
  const [cRepo, setCRepo] = useState('');
  const [cSpec, setCSpec] = useState('');
  const [cVerify, setCVerify] = useState('');
  const [cEngine, setCEngine] = useState<'local' | 'codex' | 'gemini' | 'claude'>('local');

  async function loadAll() {
    try {
      const [tRes, wRes, qRes] = await Promise.all([
        api.tasksList(),
        api.workOrdersList(),
        api.queueStatus(),
      ]);
      setTasks(tRes.tasks);
      setRuns(tRes.runs);
      setWorkOrders(wRes.items);
      setQueue(qRes);
    } catch {
      // ignore transient
    }
  }

  useEffect(() => {
    loadAll();
  }, [refreshTick]);

  async function handleImport() {
    setBusyId('import');
    try {
      const res = await api.tasksImport();
      onToast(
        res.imported > 0
          ? `${res.imported} rotinas encontradas do Claude e Codex (começam desligadas por segurança).`
          : 'Nenhuma rotina nova encontrada.'
      );
      await loadAll();
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao importar.');
    } finally {
      setBusyId(null);
    }
  }

  async function handleToggle(t: ScheduledTask) {
    await api.taskToggle(t.id, !t.enabled);
    await loadAll();
    onRefresh();
  }

  async function handleModeChange(t: ScheduledTask, tier: string, provider: string) {
    await api.taskUpdateTier(t.id, tier, provider, t.escalate_provider || 'claude');
    onToast(`Modo de "${t.name}" atualizado.`);
    await loadAll();
  }

  async function handleRunTask(id: string) {
    setBusyId(id);
    try {
      const run = await api.taskRun(id);
      setExpandedTaskId(id);
      onToast(
        run.status === 'succeeded'
          ? 'Rotina executada com sucesso!'
          : run.status === 'escalated'
            ? `Rotina escalada para ${run.provider_used}.`
            : 'Rotina terminou com erro — veja o resultado.'
      );
      await loadAll();
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao executar rotina.');
    } finally {
      setBusyId(null);
    }
  }

  async function handleCreateRoutine(e: React.FormEvent) {
    e.preventDefault();
    if (!rName.trim() || !rPrompt.trim()) return;
    const opt = MODE_OPTIONS.find((o) => o.tier === rTier) ?? MODE_OPTIONS[1];
    await api.taskCreate({
      name: rName.trim(),
      description: '',
      tier: opt.tier,
      provider: opt.provider,
      escalate_provider: 'claude',
      schedule: rSchedule.trim() || 'manual',
      enabled: false,
      notify_policy: 'always',
      command: opt.tier === 't0_script' ? rPrompt.trim() : undefined,
      prompt: opt.tier === 't0_script' ? undefined : rPrompt.trim(),
    });
    setRName('');
    setRPrompt('');
    setShowNewRoutine(false);
    onToast('Rotina criada!');
    await loadAll();
    onRefresh();
  }

  async function handleDispatchCode(e: React.FormEvent) {
    e.preventDefault();
    if (!cTitle.trim() || !cRepo.trim() || !cSpec.trim()) return;
    setBusyId('new-code');
    try {
      const wo = await api.workOrderCreateWithEngine({
        title: cTitle.trim(),
        repo_path: cRepo.trim(),
        spec: cSpec.trim(),
        verify_cmd: cVerify.trim() || undefined,
        target_engine: cEngine,
      });
      setCTitle('');
      setCSpec('');
      setCVerify('');
      setShowNewCode(false);
      setExpandedWoId(wo.id);
      onToast(
        cEngine === 'local'
          ? 'Micro-tarefa enviada para sua GPU local gratuita.'
          : `Tarefa enviada diretamente para a assinatura ${cEngine.toUpperCase()}.`
      );
      await loadAll();
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao criar tarefa.');
    } finally {
      setBusyId(null);
    }
  }

  async function handleAuditWo(woId: string) {
    setAuditingWoId(woId);
    try {
      const rep = await api.workOrderAudit(woId, auditReviewer);
      setAuditByWo((prev) => ({ ...prev, [woId]: rep }));
      onToast(`Auditoria 1-rodada concluída (${rep.verdict}) via ${rep.reviewer_model}.`);
      await loadAll();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Falha ao auditar diff.');
    } finally {
      setAuditingWoId(null);
    }
  }

  async function handleApplyWo(id: string) {
    setBusyId(id);
    try {
      await api.workOrderApply(id);
      onToast('Alterações aplicadas no seu projeto!');
      await loadAll();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Não foi possível aplicar.');
    } finally {
      setBusyId(null);
    }
  }

  async function handleEscalateWo(id: string) {
    setBusyId(id);
    try {
      await api.workOrderEscalate(id, 'claude');
      onToast('Tarefa enviada para o Claude finalizar.');
      await loadAll();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Falha ao enviar para o Claude.');
    } finally {
      setBusyId(null);
    }
  }

  return (
    <div>
      <div className="eq-hero">
        <div>
          <h1 className="eq-title">Tarefas e Rotinas</h1>
          <p className="eq-subtitle">
            Rode tarefas repetitivas de graça no seu PC e só use suas assinaturas quando realmente
            precisar.
          </p>
        </div>

        <div className="eq-seg">
          <button
            className={`eq-seg-btn ${section === 'routines' ? 'active' : ''}`}
            onClick={() => setSection('routines')}
          >
            Rotinas ({tasks.length})
          </button>
          <button
            className={`eq-seg-btn ${section === 'code' ? 'active' : ''}`}
            onClick={() => setSection('code')}
          >
            Tarefas de código ({workOrders.length})
          </button>
          <button
            className={`eq-seg-btn ${section === 'orchestrator' ? 'active' : ''}`}
            onClick={() => setSection('orchestrator')}
          >
            Orquestrador (DAG & Leases)
          </button>
        </div>
      </div>

      {/* SECTION 1: ROUTINES */}
      {section === 'routines' && (
        <div>
          <div style={{ display: 'flex', gap: 10, marginBottom: 16, flexWrap: 'wrap' }}>
            <button className="eq-btn primary" onClick={() => setShowNewRoutine((v) => !v)}>
              <Plus size={15} /> Nova rotina
            </button>
            <button
              className="eq-btn"
              disabled={busyId === 'import'}
              onClick={handleImport}
            >
              <Download size={14} /> Buscar do Claude e Codex
            </button>
          </div>

          {showNewRoutine && (
            <form onSubmit={handleCreateRoutine} className="eq-card">
              <h2 className="eq-section-title" style={{ marginBottom: 14 }}>
                Criar nova rotina
              </h2>
              <div className="eq-grid-2">
                <div className="eq-field">
                  <label className="eq-label">Nome</label>
                  <input
                    className="eq-input"
                    placeholder="Ex: Conferir backup todo dia"
                    value={rName}
                    onChange={(e) => setRName(e.target.value)}
                    required
                  />
                </div>
                <div className="eq-field">
                  <label className="eq-label">Horário (cron ou manual)</label>
                  <input
                    className="eq-input"
                    placeholder="0 9 * * * (todo dia às 09:00)"
                    value={rSchedule}
                    onChange={(e) => setRSchedule(e.target.value)}
                  />
                </div>
              </div>
              <div className="eq-field">
                <label className="eq-label">Como executar</label>
                <div className="eq-seg">
                  {MODE_OPTIONS.map((o) => (
                    <button
                      key={o.tier}
                      type="button"
                      className={`eq-seg-btn ${rTier === o.tier ? 'active' : ''}`}
                      onClick={() => setRTier(o.tier)}
                    >
                      {o.label}
                    </button>
                  ))}
                </div>
              </div>
              <div className="eq-field">
                <label className="eq-label">
                  {rTier === 't0_script' ? 'Comando a executar' : 'O que a IA deve fazer'}
                </label>
                <textarea
                  className="eq-textarea"
                  value={rPrompt}
                  onChange={(e) => setRPrompt(e.target.value)}
                  required
                />
              </div>
              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                <button type="button" className="eq-btn soft" onClick={() => setShowNewRoutine(false)}>
                  Cancelar
                </button>
                <button type="submit" className="eq-btn primary">
                  Salvar rotina
                </button>
              </div>
            </form>
          )}

          {tasks.length === 0 ? (
            <div className="eq-card eq-empty">
              Nenhuma rotina por aqui ainda. Clique em <strong>Buscar do Claude e Codex</strong>{' '}
              acima para importar as que você já usa.
            </div>
          ) : (
            tasks.map((t) => {
              const latestRun = runs.find((r) => r.task_id === t.id);
              const open = expandedTaskId === t.id;
              return (
                <div key={t.id} className="eq-card" style={{ padding: '18px 22px' }}>
                  <div
                    style={{
                      display: 'flex',
                      alignItems: 'center',
                      justifyContent: 'space-between',
                      gap: 16,
                    }}
                  >
                    <div style={{ minWidth: 0 }}>
                      <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                        <span className="eq-row-name" style={{ fontSize: 15.5 }}>
                          {t.name}
                        </span>
                        <span className="eq-pill gray">
                          {t.source === 'claude_import'
                            ? 'Do Claude'
                            : t.source === 'codex_import'
                              ? 'Do Codex'
                              : 'Equinox'}
                        </span>
                      </div>
                      <div className="eq-row-hint" style={{ marginTop: 3 }}>
                        {fmtCronHuman(t.schedule)}
                        {t.last_run_at ? ` · Última execução: ${fmtTime(t.last_run_at)}` : ''}
                      </div>
                    </div>

                    <button
                      type="button"
                      className={`eq-switch ${t.enabled ? 'on' : ''}`}
                      onClick={() => handleToggle(t)}
                      aria-label={t.enabled ? 'Desativar rotina' : 'Ativar rotina'}
                      title={t.enabled ? 'Ativa' : 'Pausada'}
                    />
                  </div>

                  <div
                    style={{
                      display: 'flex',
                      alignItems: 'center',
                      justifyContent: 'space-between',
                      gap: 12,
                      marginTop: 14,
                      paddingTop: 14,
                      borderTop: '1px solid var(--eq-line)',
                      flexWrap: 'wrap',
                    }}
                  >
                    <div className="eq-seg">
                      {MODE_OPTIONS.map((o) => (
                        <button
                          key={o.tier}
                          type="button"
                          className={`eq-seg-btn ${t.tier === o.tier ? 'active' : ''}`}
                          onClick={() => handleModeChange(t, o.tier, o.provider)}
                        >
                          {o.label}
                        </button>
                      ))}
                    </div>

                    <div style={{ display: 'flex', gap: 8 }}>
                      <button
                        className="eq-btn soft sm"
                        onClick={() => setEditingTask(editingTask?.id === t.id ? null : { ...t })}
                      >
                        <Pencil size={12} /> Editar
                      </button>
                      <button
                        className="eq-btn soft sm"
                        disabled={busyId === t.id}
                        onClick={() => handleRunTask(t.id)}
                      >
                        <Play size={13} /> {busyId === t.id ? 'Rodando…' : 'Testar agora'}
                      </button>
                      {latestRun && (
                        <button
                          className="eq-btn soft sm"
                          onClick={() => setExpandedTaskId(open ? null : t.id)}
                        >
                          {open ? 'Ocultar resultado' : 'Ver último resultado'}
                        </button>
                      )}
                      <button
                        className="eq-btn danger sm"
                        onClick={async () => {
                          await api.taskDelete(t.id);
                          onToast('Rotina removida.');
                          await loadAll();
                          onRefresh();
                        }}
                        title="Remover"
                      >
                        <Trash2 size={13} />
                      </button>
                    </div>
                  </div>

                  {editingTask?.id === t.id && (
                    <form
                      onSubmit={async (e) => {
                        e.preventDefault();
                        await api.taskUpdate(t.id, {
                          name: editingTask.name,
                          schedule: editingTask.schedule,
                          notify_policy: editingTask.notify_policy,
                          tier: editingTask.tier,
                          provider: editingTask.provider,
                          escalate_provider: editingTask.escalate_provider || undefined,
                          command: editingTask.command || undefined,
                          prompt: editingTask.prompt || undefined,
                          repo_path: editingTask.repo_path || undefined,
                        });
                        setEditingTask(null);
                        onToast('Rotina atualizada!');
                        await loadAll();
                        onRefresh();
                      }}
                      style={{
                        marginTop: 14,
                        paddingTop: 14,
                        borderTop: '1px solid var(--eq-line)',
                      }}
                    >
                      <div className="eq-grid-2">
                        <div className="eq-field">
                          <label className="eq-label">Nome</label>
                          <input
                            className="eq-input"
                            value={editingTask.name}
                            onChange={(e) => setEditingTask({ ...editingTask, name: e.target.value })}
                          />
                        </div>
                        <div className="eq-field">
                          <label className="eq-label">Horário</label>
                          <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                            <input
                              className="eq-input mono"
                              style={{ flex: 1, minWidth: 120 }}
                              value={editingTask.schedule}
                              onChange={(e) =>
                                setEditingTask({ ...editingTask, schedule: e.target.value })
                              }
                            />
                            <button
                              type="button"
                              className="eq-btn soft sm"
                              onClick={() => setEditingTask({ ...editingTask, schedule: '0 9 * * *' })}
                            >
                              09:00
                            </button>
                            <button
                              type="button"
                              className="eq-btn soft sm"
                              onClick={() => setEditingTask({ ...editingTask, schedule: '0 * * * *' })}
                            >
                              1h
                            </button>
                            <button
                              type="button"
                              className="eq-btn soft sm"
                              onClick={() => setEditingTask({ ...editingTask, schedule: 'manual' })}
                            >
                              Manual
                            </button>
                          </div>
                        </div>
                      </div>
                      <div className="eq-field">
                        <label className="eq-label">Notificações</label>
                        <div className="eq-seg">
                          <button
                            type="button"
                            className={`eq-seg-btn ${editingTask.notify_policy === 'failed_only' ? 'active' : ''}`}
                            onClick={() => setEditingTask({ ...editingTask, notify_policy: 'failed_only' })}
                          >
                            Só avisar se der erro
                          </button>
                          <button
                            type="button"
                            className={`eq-seg-btn ${editingTask.notify_policy === 'always' ? 'active' : ''}`}
                            onClick={() => setEditingTask({ ...editingTask, notify_policy: 'always' })}
                          >
                            Sempre avisar
                          </button>
                        </div>
                      </div>
                      {editingTask.tier === 't0_script' ? (
                        <div className="eq-field">
                          <label className="eq-label">Comando grátis (Script T0)</label>
                          <input
                            className="eq-input mono"
                            placeholder="Ex: python check_backup.py"
                            value={editingTask.command ?? ''}
                            onChange={(e) =>
                              setEditingTask({ ...editingTask, command: e.target.value })
                            }
                          />
                        </div>
                      ) : (
                        <div className="eq-field">
                          <label className="eq-label">Instruções para a IA</label>
                          <textarea
                            className="eq-textarea"
                            rows={3}
                            value={editingTask.prompt ?? ''}
                            onChange={(e) =>
                              setEditingTask({ ...editingTask, prompt: e.target.value })
                            }
                          />
                        </div>
                      )}
                      <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                        <button
                          type="button"
                          className="eq-btn soft sm"
                          onClick={() => setEditingTask(null)}
                        >
                          Cancelar
                        </button>
                        <button type="submit" className="eq-btn primary sm">
                          Salvar rotina
                        </button>
                      </div>
                    </form>
                  )}

                  {open && latestRun && (
                    <div className="eq-output-box" style={{ marginTop: 14, maxHeight: 240, overflowY: 'auto' }}>
                      {latestRun.output || '(sem saída)'}
                    </div>
                  )}
                </div>
              );
            })
          )}
        </div>
      )}

      {/* SECTION 2: CODE TASKS */}
      {section === 'code' && (
        <div>
          <div
            style={{
              display: 'flex',
              alignItems: 'center',
              justifyContent: 'space-between',
              gap: 10,
              flexWrap: 'wrap',
              marginBottom: 16,
            }}
          >
            <button className="eq-btn primary" onClick={() => setShowNewCode((v) => !v)}>
              <Plus size={15} /> Nova tarefa no PC (Grátis)
            </button>
            {queue && (
              <span
                className={`eq-pill ${
                  queue.pressure === 'protected' || queue.pressure === 'tight'
                    ? 'amber'
                    : queue.pressure === 'busy'
                      ? 'blue'
                      : 'green'
                }`}
              >
                {queue.summary_pt}
              </span>
            )}
          </div>

          {showNewCode && (
            <form onSubmit={handleDispatchCode} className="eq-card">
              <h2 className="eq-section-title" style={{ marginBottom: 4 }}>
                Mandar tarefa para sua IA local
              </h2>
              <p className="eq-section-desc" style={{ marginBottom: 16 }}>
                O Equinox cria uma cópia segura do projeto, faz as edições com seu modelo local e
                mostra tudo antes de aplicar.
              </p>
              <div className="eq-grid-2">
                <div className="eq-field">
                  <label className="eq-label">O que você quer fazer?</label>
                  <input
                    className="eq-input"
                    placeholder="Ex: Adicionar testes na função de cálculo"
                    value={cTitle}
                    onChange={(e) => setCTitle(e.target.value)}
                    required
                  />
                </div>
                <div className="eq-field">
                  <label className="eq-label">Pasta do projeto</label>
                  <input
                    className="eq-input mono"
                    placeholder="Ex: D:\Dev\meu-projeto"
                    value={cRepo}
                    onChange={(e) => setCRepo(e.target.value)}
                    required
                  />
                </div>
              </div>
              <div className="eq-field">
                <label className="eq-label">Instruções detalhadas</label>
                <textarea
                  className="eq-textarea"
                  rows={4}
                  placeholder="Explique o passo a passo que a IA local deve seguir..."
                  value={cSpec}
                  onChange={(e) => setCSpec(e.target.value)}
                  required
                />
              </div>
              <div className="eq-grid-2">
                <div className="eq-field">
                  <label className="eq-label">Comando para testar depois (opcional)</label>
                  <input
                    className="eq-input mono"
                    placeholder="Ex: npm test  ou  cargo test"
                    value={cVerify}
                    onChange={(e) => setCVerify(e.target.value)}
                  />
                </div>
                <div className="eq-field">
                  <label className="eq-label">Motor de execução</label>
                  <select
                    className="eq-input"
                    value={cEngine}
                    onChange={(e) =>
                      setCEngine(e.target.value as 'local' | 'codex' | 'gemini' | 'claude')
                    }
                  >
                    <option value="local">GPU Local grátis (micro-fatias 1–2 arqs)</option>
                    <option value="codex">Codex CLI (assinatura · código pesado)</option>
                    <option value="gemini">Gemini CLI (assinatura · código pesado)</option>
                    <option value="claude">Claude CLI (assinatura · código pesado)</option>
                  </select>
                </div>
              </div>
              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                <button type="button" className="eq-btn soft" onClick={() => setShowNewCode(false)}>
                  Cancelar
                </button>
                <button type="submit" className="eq-btn primary" disabled={busyId === 'new-code'}>
                  {busyId === 'new-code'
                    ? 'Enviando…'
                    : cEngine === 'local'
                      ? 'Executar grátis no PC'
                      : `Delegar para ${cEngine.toUpperCase()}`}
                </button>
              </div>
            </form>
          )}

          {workOrders.length === 0 ? (
            <div className="eq-card eq-empty">
              Nenhuma tarefa de código ainda. Você pode criar uma acima, ou o Claude/Codex podem
              enviar tarefas automaticamente pra cá depois de conectados.
            </div>
          ) : (
            workOrders.map((wo) => {
              const open = expandedWoId === wo.id;
              const parsedAudit: DiffAuditReport | null =
                auditByWo[wo.id] ??
                (wo.audit_report
                  ? (() => {
                      try {
                        return JSON.parse(wo.audit_report) as DiffAuditReport;
                      } catch {
                        return null;
                      }
                    })()
                  : null);
              const qScore = wo.quality_score ?? 0;
              const qClass = qScore >= 75 ? 'high' : qScore >= 50 ? 'mid' : 'low';
              return (
                <div key={wo.id} className="eq-card">
                  <div className="eq-card-head" style={{ marginBottom: 8 }}>
                    <div>
                      <div className="eq-row-name" style={{ fontSize: 15.5 }}>
                        {wo.title}
                      </div>
                      <div className="eq-row-hint" style={{ display: 'flex', alignItems: 'center', flexWrap: 'wrap', gap: 6, marginTop: 4 }}>
                        <span>
                          {wo.repo_path} · {wo.steps_taken} passos
                          {wo.duration_ms > 0 ? ` · ${(wo.duration_ms / 1000).toFixed(0)}s` : ''}
                        </span>
                        <span className="eq-pill gray">via {wo.requested_by}</span>
                        {wo.local_model && (
                          <span className="eq-pill blue mono" style={{ fontSize: 11.5 }}>
                            {fmtModelName(wo.local_model)}
                          </span>
                        )}
                        {wo.task_category && wo.task_category !== 'other' && (
                          <span className="eq-pill gray">{wo.task_category}</span>
                        )}
                        {(wo.diff_lines_added > 0 || wo.diff_lines_removed > 0) && (
                          <span className="eq-pill gray mono" style={{ fontSize: 11.5 }}>
                            +{wo.diff_lines_added} / -{wo.diff_lines_removed}
                          </span>
                        )}
                        {wo.frontier_tokens_saved > 0 && (
                          <span className="eq-pill green">
                            ~{fmtTokens(wo.frontier_tokens_saved)} tok poupados
                          </span>
                        )}
                      </div>
                    </div>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                      {qScore > 0 && (
                        <span className={`eq-score-badge ${qClass}`} title="Nota empírica do Work Order (0–100)">
                          {qScore}/100
                        </span>
                      )}
                      <span
                        className={`eq-pill ${
                          wo.status === 'succeeded' || wo.status === 'applied'
                            ? 'green'
                            : wo.status === 'running' || wo.status === 'queued'
                              ? 'amber'
                              : wo.status === 'failed'
                                ? 'red'
                                : 'blue'
                        }`}
                      >
                        {wo.status === 'succeeded' && <CheckCircle2 size={13} />}
                        {humanWoStatus(wo.status)}
                      </span>
                    </div>
                  </div>

                  {(wo.summary || wo.error) && (
                    <div className="eq-output-box" style={{ marginBottom: 12 }}>
                      {wo.error || wo.summary}
                    </div>
                  )}

                  <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap', alignItems: 'center' }}>
                    {wo.git_diff && (
                      <button
                        className="eq-btn soft sm"
                        onClick={() => setExpandedWoId(open ? null : wo.id)}
                      >
                        {open ? 'Ocultar alterações' : 'Ver alterações'}
                      </button>
                    )}
                    {wo.git_diff && (
                      <div style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                        <select
                          className="eq-input"
                          style={{ padding: '4px 9px', fontSize: 12, width: 'auto', height: 30 }}
                          value={auditReviewer}
                          onChange={(e) =>
                            setAuditReviewer(
                              e.target.value as 'local' | 'claude' | 'codex' | 'gemini'
                            )
                          }
                          aria-label="Revisor da auditoria 1-rodada"
                        >
                          <option value="local">Auditar: GPU Local (grátis)</option>
                          <option value="claude">Auditar: Claude</option>
                          <option value="codex">Auditar: Codex</option>
                          <option value="gemini">Auditar: Gemini</option>
                        </select>
                        <button
                          className="eq-btn sm"
                          disabled={auditingWoId === wo.id}
                          onClick={() => handleAuditWo(wo.id)}
                        >
                          <ShieldCheck size={13} />
                          {auditingWoId === wo.id ? 'Auditando…' : 'Auditar Diff (2ª Opinião)'}
                        </button>
                      </div>
                    )}
                    {wo.worktree_path && wo.git_diff && wo.status !== 'applied' && (
                      <button
                        className="eq-btn green sm"
                        disabled={busyId === wo.id}
                        onClick={() => handleApplyWo(wo.id)}
                      >
                        <GitBranch size={13} /> Aplicar no projeto
                      </button>
                    )}
                    {wo.status === 'failed' && (
                      <button
                        className="eq-btn sm"
                        disabled={busyId === wo.id}
                        onClick={() => handleEscalateWo(wo.id)}
                      >
                        <ArrowUpRight size={13} /> Pedir ajuda ao Claude
                      </button>
                    )}
                    <button className="eq-btn soft sm" onClick={() => toggleSteps(wo.id)}>
                      {expandedStepsWoId === wo.id ? 'Ocultar passos' : 'Ver passos'}
                    </button>
                  </div>

                  {parsedAudit && (
                    <div className="eq-audit-box">
                      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
                        <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                          <strong style={{ fontSize: 13 }}>Auditoria 1-Rodada</strong>
                          <span
                            className={`eq-pill ${
                              parsedAudit.verdict === 'clean'
                                ? 'green'
                                : parsedAudit.verdict === 'critical'
                                  ? 'red'
                                  : 'amber'
                            }`}
                          >
                            {parsedAudit.verdict === 'clean'
                              ? 'Limpo'
                              : parsedAudit.verdict === 'critical'
                                ? 'Bug Crítico'
                                : 'Atenção'}
                          </span>
                          <span className="mono" style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                            via {fmtModelName(parsedAudit.reviewer_model)} · {(parsedAudit.duration_ms / 1000).toFixed(1)}s
                          </span>
                        </div>
                      </div>
                      <div style={{ fontSize: 13, color: 'var(--eq-ink-1)', marginTop: 6 }}>
                        {parsedAudit.summary}
                      </div>
                      {parsedAudit.findings && parsedAudit.findings.length > 0 && (
                        <div>
                          {parsedAudit.findings.map((f, idx) => (
                            <div key={idx} className="eq-audit-finding">
                              <div style={{ display: 'flex', alignItems: 'center', gap: 6, marginBottom: 4 }}>
                                <span
                                  className={`eq-pill ${f.severity === 'critical' ? 'red' : 'amber'}`}
                                  style={{ padding: '1px 7px', fontSize: 11 }}
                                >
                                  {f.severity === 'critical' ? 'Crítico' : 'Alerta'}
                                </span>
                                <code style={{ fontSize: 11.5 }}>
                                  {f.file}
                                  {f.line ? `:${f.line}` : ''}
                                </code>
                              </div>
                              <div>{f.issue}</div>
                              {f.fix && (
                                <div style={{ color: 'var(--eq-green)', marginTop: 3 }}>
                                  Correção: {f.fix}
                                </div>
                              )}
                            </div>
                          ))}
                        </div>
                      )}
                    </div>
                  )}

                  {expandedStepsWoId === wo.id && (
                    <div className="eq-output-box" style={{ marginTop: 12, maxHeight: 240, overflowY: 'auto' }}>
                      {!stepsByWo[wo.id] ? (
                        'Carregando passos…'
                      ) : (
                        stepsByWo[wo.id].map((s) => (
                          <div key={s.id}>
                            #{s.step_no} · {s.tool_name || s.actor} ({s.duration_ms} ms)
                            {s.input_summary ? ` — ${s.input_summary}` : ''}
                          </div>
                        ))
                      )}
                    </div>
                  )}

                  {open && wo.git_diff && (
                    <div className="eq-code-box" style={{ marginTop: 12, maxHeight: 340, overflowY: 'auto' }}>
                      {wo.git_diff.split('\n').map((line, i) => (
                        <span
                          key={i}
                          className={
                            line.startsWith('+') && !line.startsWith('+++')
                              ? 'eq-diff-add'
                              : line.startsWith('-') && !line.startsWith('---')
                                ? 'eq-diff-del'
                                : undefined
                          }
                        >
                          {line || ' '}
                          {'\n'}
                        </span>
                      ))}
                    </div>
                  )}
                </div>
              );
            })
          )}
        </div>
      )}

      {section === 'orchestrator' && (
        <OrchestratorPanel
          refreshTick={refreshTick}
          onRefresh={onRefresh}
          onToast={onToast}
        />
      )}
    </div>
  );
}

function humanWoStatus(s: string): string {
  switch (s) {
    case 'queued':
      return 'Na fila';
    case 'running':
      return 'Trabalhando…';
    case 'succeeded':
      return 'Pronta para revisar';
    case 'applied':
      return 'Aplicada';
    case 'escalated':
      return 'Resolvida na assinatura';
    case 'failed':
      return 'Precisou de ajuda';
    default:
      return s;
  }
}
