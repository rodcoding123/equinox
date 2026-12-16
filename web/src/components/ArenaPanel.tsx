import { useEffect, useState } from 'react';
import {
  Check,
  CheckCircle2,
  FlaskConical,
  Play,
  Plus,
  Sparkles,
  Square,
  Trash2,
  Trophy,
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
  fmtTime,
} from '../api';
import { fetchCached, getCached, invalidateCachedPrefix, setCached } from '../cache';

interface Props {
  onRefresh: () => void;
  onToast: (msg: string) => void;
}

function scoreTone(score: number): 'green' | 'amber' | 'red' {
  if (score >= 78) return 'green';
  if (score >= 52) return 'amber';
  return 'red';
}

export function ArenaPanel({ onRefresh, onToast }: Props) {
  const [data, setData] = useState<ArenaOverview | null>(() => getCached('arena'));
  const [selectedSuite, setSelectedSuite] = useState<string>('codigo_tools');
  const [selectedModels, setSelectedModels] = useState<string[]>(() => {
    const cached = getCached<ArenaOverview>('arena');
    return cached?.installed_models ?? [];
  });
  const [progress, setProgress] = useState<ArenaProgressState>(
    () =>
      getCached<ArenaOverview>('arena')?.progress ?? {
        running: false,
        run_id: null,
        suite: 'codigo_tools',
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
    setBusy('run');
    setInspectedCell(null);
    try {
      const prog = await api.arenaRun({
        suite: selectedSuite,
        models: selectedModels,
      });
      setProgress(prog);
      onToast(`Arena iniciada: ${selectedModels.length} modelo(s) na suite selecionada.`);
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

  async function handleGeneratePersonal() {
    setBusy('personal');
    try {
      const r = await api.arenaGeneratePersonal();
      setSelectedSuite('personal');
      invalidateCachedPrefix('arena');
      await loadArena(true);
      onToast(r.message);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao gerar suite personalizada.');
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
      onToast(err instanceof Error ? err.message : 'Erro ao remover tarefa.');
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
  const suiteTasks = (data?.tasks ?? []).filter((t) => t.suite === selectedSuite);
  const runs = data?.runs ?? [];
  const activeRun: ArenaRunResult | null =
    runs.find((r) => r.id === activeRunId) ?? runs[0] ?? null;

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
      {/* 1. 1-Click Benchmark Launcher Card */}
      <div className="st-panel">
        <div className="st-row" style={{ alignItems: 'flex-start', gap: 12, flexWrap: 'wrap' }}>
          <div style={{ flex: 1, minWidth: 240 }}>
            <div className="st-row-title" style={{ display: 'flex', alignItems: 'center', gap: 7 }}>
              <FlaskConical size={14} />
              <span>Arena Local — Benchmark Customizado ($0)</span>
            </div>
            <div className="st-row-sub" style={{ marginTop: 2 }}>
              Testa vários modelos na sua própria GPU em sequência justa (1 por vez, com aquecimento de VRAM) usando tarefas reais do seu dia a dia.
            </div>
          </div>

          <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
            <button
              className="eq-btn soft sm"
              disabled={busy === 'personal' || progress.running}
              onClick={handleGeneratePersonal}
              title="Analisa seus projetos e memórias para criar uma suite feita sob medida pro seu stack"
            >
              <Sparkles size={12} /> {busy === 'personal' ? 'Gerando…' : 'Gerar do meu stack'}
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
              >
                <Play size={12} /> Rodar Arena ({selectedModels.length})
              </button>
            )}
          </div>
        </div>

        {/* Model Selector Chips */}
        <div style={{ padding: '10px 16px', borderTop: '1px solid var(--eq-line)', background: 'var(--eq-canvas)' }}>
          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', marginBottom: 6 }}>
            <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--eq-ink-2)' }}>
              Modelos na sua máquina ({selectedModels.length}/{installedModels.length} selecionados)
            </span>
            {installedModels.length > 1 && (
              <button
                className="eq-btn ghost sm"
                style={{ padding: '1px 6px', fontSize: 11 }}
                onClick={() =>
                  setSelectedModels(
                    selectedModels.length === installedModels.length ? [] : installedModels
                  )
                }
              >
                {selectedModels.length === installedModels.length ? 'Limpar' : 'Todos'}
              </button>
            )}
          </div>
          {installedModels.length === 0 ? (
            <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
              Nenhum modelo Ollama detectado — baixe 1 ou mais na aba <strong>Catálogo & Radar</strong>.
            </div>
          ) : (
            <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
              {installedModels.map((m) => {
                const picked = selectedModels.includes(m);
                const isActive = data?.active_model === m;
                return (
                  <button
                    key={m}
                    type="button"
                    disabled={progress.running}
                    className={`eq-btn sm ${picked ? 'primary' : 'soft'}`}
                    style={{ fontSize: 11.5, padding: '4px 10px' }}
                    onClick={() => toggleModel(m)}
                  >
                    {picked && <Check size={11} />}
                    <span className="mono">{m}</span>
                    {isActive && <span style={{ opacity: 0.7, fontSize: 10 }}>· ativo</span>}
                  </button>
                );
              })}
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

      {/* 2. Podium & Head-to-Head Matrix (Latest or Selected Run) */}
      {activeRun && activeRun.results.length > 0 && (
        <div className="st-panel">
          <div className="st-row" style={{ background: 'var(--eq-green-bg)', alignItems: 'center' }}>
            <div style={{ minWidth: 0 }}>
              <div className="st-row-title" style={{ display: 'flex', alignItems: 'center', gap: 7, flexWrap: 'wrap' }}>
                <Trophy size={14} color="#15803d" />
                <span>{activeRun.suite_label_pt}</span>
                <span className="eq-pill green">{activeRun.duration_secs}s</span>
                <span style={{ fontSize: 11.5, fontWeight: 400, color: 'var(--eq-ink-2)' }}>
                  {fmtTime(activeRun.created_at)}
                </span>
              </div>
              <div className="st-row-sub" style={{ marginTop: 2, color: 'var(--eq-ink)' }}>
                {activeRun.summary_pt}
              </div>
            </div>

            <div style={{ display: 'flex', gap: 6, flexShrink: 0, alignItems: 'center' }}>
              {runs.length > 1 && (
                <select
                  className="eq-input"
                  style={{ width: 'auto', fontSize: 11.5, padding: '4px 8px' }}
                  value={activeRun.id}
                  onChange={(e) => {
                    setActiveRunId(e.target.value);
                    setInspectedCell(null);
                  }}
                >
                  {runs.map((r) => (
                    <option key={r.id} value={r.id}>
                      {r.suite_label_pt} · {fmtTime(r.created_at)} ({r.winner_model || '—'})
                    </option>
                  ))}
                </select>
              )}
              {activeRun.winner_model && activeRun.winner_model !== data?.active_model && (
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

          {/* Ranked Podium Rows */}
          {activeRun.results.map((mr) => (
            <div key={mr.model} className="st-row" style={{ alignItems: 'center' }}>
              <div style={{ display: 'flex', alignItems: 'center', gap: 10, minWidth: 0 }}>
                <span className={`eq-pill ${mr.rank === 1 ? 'green' : 'gray'}`}>#{mr.rank}</span>
                <div style={{ minWidth: 0 }}>
                  <div className="st-row-title mono" style={{ fontSize: 13 }}>
                    {mr.model}
                    {mr.model === data?.active_model && (
                      <span className="eq-pill green" style={{ marginLeft: 6, fontFamily: 'inherit' }}>
                        Ativo
                      </span>
                    )}
                  </div>
                  <div className="st-row-sub" style={{ fontVariantNumeric: 'tabular-nums' }}>
                    Qualidade {mr.quality_avg.toFixed(0)}/100 · {mr.checks_passed}/{mr.checks_total} checks ({mr.pass_rate_pct.toFixed(0)}%) · {mr.speed_avg_tps.toFixed(0)} tok/s · {mr.avg_latency_secs.toFixed(1)}s médios
                  </div>
                </div>
              </div>
              <div style={{ display: 'flex', alignItems: 'center', gap: 10, flexShrink: 0 }}>
                <div style={{ textAlign: 'right', fontVariantNumeric: 'tabular-nums' }}>
                  <div style={{ fontSize: 18, fontWeight: 700, letterSpacing: '-0.02em' }}>
                    {mr.overall_score.toFixed(1)}
                    <span style={{ fontSize: 11, fontWeight: 400, color: 'var(--eq-ink-3)' }}>/100</span>
                  </div>
                </div>
                {mr.model !== data?.active_model && (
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
          ))}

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
                              {cell.total_score} · {cell.tokens_per_sec.toFixed(0)} t/s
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
                  <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginBottom: 8 }}>
                    <div style={{ fontSize: 12.5, fontWeight: 600 }}>
                      <span className="mono">{inspectedCell.model}</span> — {inspectedCell.outcome.task_title}
                      <span style={{ marginLeft: 8, fontWeight: 400, color: 'var(--eq-ink-3)' }}>
                        {inspectedCell.outcome.tokens_per_sec} tok/s · {(inspectedCell.outcome.duration_ms / 1000).toFixed(1)}s
                      </span>
                    </div>
                    <button className="st-icon-btn" onClick={() => setInspectedCell(null)}>
                      <X size={13} />
                    </button>
                  </div>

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
        </div>
      )}

      {/* 3. Suite Tasks List (Toggle / Customize / Delete) */}
      <div className="st-panel">
        <div className="st-row" style={{ background: 'var(--eq-canvas)' }}>
          <div style={{ fontSize: 12, fontWeight: 600, color: 'var(--eq-ink-2)' }}>
            Tarefas nesta suite ({suiteTasks.filter((t) => t.enabled).length} ativas de {suiteTasks.length})
          </div>
          {selectedSuite === 'personal' && suiteTasks.length === 0 && (
            <button className="eq-btn primary sm" onClick={handleGeneratePersonal}>
              <Sparkles size={12} /> Criar agora do meu stack
            </button>
          )}
        </div>

        {suiteTasks.length === 0 ? (
          <div className="eq-empty" style={{ padding: 22 }}>
            {selectedSuite === 'personal'
              ? 'Clique em "Gerar do meu stack" para criar tarefas baseadas nos seus projetos reais.'
              : 'Nenhuma tarefa customizada ainda — clique em "+ Nova tarefa" para testar seus próprios prompts.'}
          </div>
        ) : (
          suiteTasks.map((t) => (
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
                    {t.require_json && <span className="eq-pill blue" style={{ fontSize: 10 }}>JSON</span>}
                    {t.max_words && <span className="eq-pill gray" style={{ fontSize: 10 }}>≤{t.max_words}w</span>}
                    <span style={{ fontSize: 10.5, color: 'var(--eq-ink-3)' }}>peso {t.weight}×</span>
                  </div>
                  <div className="st-row-sub" style={{ marginTop: 2 }}>
                    {t.prompt.length > 130 ? `${t.prompt.slice(0, 130)}…` : t.prompt}
                  </div>
                </div>
              </div>
              {!t.is_builtin && (
                <button
                  className="st-icon-btn"
                  title="Remover tarefa"
                  onClick={() => handleDeleteTask(t.id)}
                >
                  <Trash2 size={13} />
                </button>
              )}
            </div>
          ))
        )}
      </div>

      {/* Clean New Custom Task Modal */}
      {newTaskOpen && (
        <div className="st-backdrop center" onClick={() => setNewTaskOpen(false)}>
          <div className="st-modal" style={{ maxWidth: 520 }} onClick={(e) => e.stopPropagation()}>
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">Nova tarefa de benchmark customizada</h3>
              <button className="st-icon-btn" onClick={() => setNewTaskOpen(false)}>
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
                    <option value="tool_calling">tool_calling</option>
                    <option value="testing">testing</option>
                    <option value="sql">sql</option>
                    <option value="debugging">debugging</option>
                    <option value="summary">summary</option>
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
          </div>
        </div>
      )}
    </div>
  );
}
