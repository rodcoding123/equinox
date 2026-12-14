import { useEffect, useState } from 'react';
import {
  ArrowRight,
  BarChart3,
  Check,
  Copy,
  Cpu,
  GitBranch,
  Layers,
  RefreshCw,
  ShieldCheck,
  Trash2,
} from 'lucide-react';
import {
  api,
  fmtTime,
  fmtTokens,
  LiveSession,
  OverviewPayload,
  ProviderMetricsReport,
  QueueStatus,
  SessionHandoff,
} from '../api';

interface Props {
  overview: OverviewPayload;
  onRefresh: () => void;
  onToast: (msg: string) => void;
}

const PROVIDER_META: Record<string, { letter: string; cls: string; name: string }> = {
  claude: { letter: 'C', cls: 'claude', name: 'Claude' },
  codex: { letter: 'O', cls: 'codex', name: 'Codex' },
  gemini: { letter: 'G', cls: 'gemini', name: 'Gemini' },
  local: { letter: 'L', cls: 'local', name: 'IA Local (PC)' },
};

const TARGET_OPTIONS = [
  { id: 'any', label: 'Qualquer IA' },
  { id: 'claude', label: 'Claude' },
  { id: 'codex', label: 'Codex' },
  { id: 'gemini', label: 'Gemini' },
  { id: 'local', label: 'IA Local' },
] as const;

export function RelayMetricsPanel({ overview, onRefresh, onToast }: Props) {
  const [days, setDays] = useState<1 | 7 | 30>(1);
  const [metrics, setMetrics] = useState<ProviderMetricsReport | null>(null);
  const [sessions, setSessions] = useState<LiveSession[]>([]);
  const [handoffs, setHandoffs] = useState<SessionHandoff[]>([]);
  const [queue, setQueue] = useState<QueueStatus | null>(overview.queue ?? null);
  const [loading, setLoading] = useState(false);

  // Inline relay composer state
  const [selectedSessionId, setSelectedSessionId] = useState<string | null>(null);
  const [targetProvider, setTargetProvider] = useState<string>('any');
  const [nextStepNote, setNextStepNote] = useState('');
  const [autoWipCommit, setAutoWipCommit] = useState(false);
  const [capturing, setCapturing] = useState(false);
  const [freshHandoff, setFreshHandoff] = useState<SessionHandoff | null>(null);
  const [savingQueue, setSavingQueue] = useState(false);

  useEffect(() => {
    if (overview.queue) setQueue(overview.queue);
  }, [overview.queue]);

  async function loadAll(d = days) {
    setLoading(true);
    try {
      const [m, s, h, q] = await Promise.all([
        api.metricsProviders(d),
        api.liveSessions(),
        api.handoffsList(),
        api.queueStatus(),
      ]);
      setMetrics(m);
      setSessions(s.sessions);
      setHandoffs(h.items);
      setQueue(q);
    } catch {
      // ignore transient poll errors
    } finally {
      setLoading(false);
    }
  }

  useEffect(() => {
    loadAll(days);
  }, [days]);

  async function copyText(text: string, label: string) {
    try {
      await navigator.clipboard.writeText(text);
      onToast(label);
    } catch {
      onToast('Não foi possível copiar automaticamente.');
    }
  }

  function shortResumeCmd(id: string) {
    return `Retome o handoff ${id} do Equinox usando equinox_resume_handoff(handoff_id="${id}") e continue exatamente de onde parou sem refazer nada.`;
  }

  async function handleCapture(session: LiveSession) {
    setCapturing(true);
    try {
      const created = await api.handoffCapture({
        live_session_id: session.id,
        target_provider: targetProvider,
        pending_next_steps: nextStepNote.trim() || undefined,
        auto_wip_commit: autoWipCommit,
      });
      setFreshHandoff(created);
      setSelectedSessionId(null);
      setNextStepNote('');
      setAutoWipCommit(false);
      onToast(`Bastão ${created.id} pronto! Copie em 1 clique para continuar na outra IA.`);
      await loadAll(days);
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao criar passagem de bastão.');
    } finally {
      setCapturing(false);
    }
  }

  async function handleQueueLimit(maxConc: number) {
    setSavingQueue(true);
    try {
      const res = await api.queueConfig({ max_concurrent_local_jobs: maxConc });
      setQueue(res.queue);
      onToast(
        maxConc === 1
          ? 'Fila ajustada para 1 tarefa local por vez (máxima fluidez do PC).'
          : `Fila ajustada para até ${maxConc} tarefas locais simultâneas.`
      );
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao ajustar fila.');
    } finally {
      setSavingQueue(false);
    }
  }

  const maxBillable = Math.max(
    1,
    ...(metrics?.providers.map((p) => p.billable_tokens + p.tokens_saved) ?? [1])
  );

  const pressurePill =
    queue?.pressure === 'protected'
      ? { cls: 'amber', text: 'Proteção ativa' }
      : queue?.pressure === 'tight'
        ? { cls: 'amber', text: 'Memória justa' }
        : queue?.pressure === 'busy'
          ? { cls: 'blue', text: `${queue.running_count} rodando · ${queue.queued_count} na fila` }
          : { cls: 'green', text: 'PC suave' };

  return (
    <>
      {/* Card 1: Per-Provider Token Consumption & Savings */}
      <section className="eq-card">
        <div className="eq-card-head">
          <div>
            <h2 className="eq-section-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
              <BarChart3 size={17} color="var(--eq-blue)" />
              Consumo e economia por IA
            </h2>
            <p className="eq-section-desc">
              Lido direto dos seus logs locais do Claude, Codex, Antigravity e da sua GPU — sem chaves de API.
            </p>
          </div>
          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
            <div className="eq-seg">
              {([
                [1, 'Hoje'],
                [7, '7 dias'],
                [30, '30 dias'],
              ] as const).map(([val, lbl]) => (
                <button
                  key={val}
                  type="button"
                  className={`eq-seg-btn ${days === val ? 'active' : ''}`}
                  onClick={() => setDays(val)}
                >
                  {lbl}
                </button>
              ))}
            </div>
            <button
              type="button"
              className="eq-btn soft sm"
              onClick={() => loadAll(days)}
              disabled={loading}
              title="Atualizar métricas"
            >
              <RefreshCw size={13} />
            </button>
          </div>
        </div>

        {metrics ? (
          <>
            <div
              style={{
                display: 'flex',
                gap: 10,
                flexWrap: 'wrap',
                marginBottom: 14,
                fontSize: 12.5,
                color: 'var(--eq-ink-2)',
              }}
            >
              <span className="eq-pill gray">
                Nuvem (novos + saída): <strong>&nbsp;{fmtTokens(metrics.total_billable_tokens)}</strong>
              </span>
              <span className="eq-pill gray">
                Cache reutilizado: <strong>&nbsp;{fmtTokens(metrics.total_cache_tokens)}</strong>
              </span>
              <span className="eq-pill blue">
                GPU local grátis: <strong>&nbsp;{fmtTokens(metrics.total_local_tokens)}</strong>
              </span>
              <span className="eq-pill green">
                Poupados no período: <strong>&nbsp;~{fmtTokens(metrics.total_tokens_saved)}</strong>
                {metrics.overall_savings_pct > 0 ? ` (${metrics.overall_savings_pct}%)` : ''}
              </span>
            </div>

            <div className="eq-settings-group">
              {metrics.providers.map((p) => {
                const meta = PROVIDER_META[p.provider] ?? {
                  letter: p.provider[0]?.toUpperCase() ?? '?',
                  cls: 'gemini',
                  name: p.label,
                };
                const totalScale = p.billable_tokens + p.tokens_saved;
                const usedPct = Math.min(100, Math.round((p.billable_tokens / maxBillable) * 100));
                const savedPct = Math.min(
                  100 - usedPct,
                  Math.round((p.tokens_saved / maxBillable) * 100)
                );
                const isLocal = p.provider === 'local';

                return (
                  <div key={p.provider} className="eq-settings-row" style={{ alignItems: 'center' }}>
                    <div className="eq-row-left" style={{ flex: 1, minWidth: 220 }}>
                      <div className={`eq-app-badge ${meta.cls}`}>
                        {isLocal ? <Cpu size={17} /> : meta.letter}
                      </div>
                      <div style={{ flex: 1, minWidth: 0 }}>
                        <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                          <span className="eq-row-name">{meta.name}</span>
                          {p.top_model && (
                            <span style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                              {p.top_model}
                            </span>
                          )}
                          {p.active_now_count > 0 && (
                            <span className="eq-pill green" style={{ fontSize: 11, padding: '1px 7px' }}>
                              ● {p.active_now_count} ativa{p.active_now_count > 1 ? 's' : ''}
                            </span>
                          )}
                        </div>
                        <div className="eq-row-hint">
                          {isLocal
                            ? `Rodou ${fmtTokens(p.total_tokens)} tokens a custo zero no seu PC.`
                            : `${p.sessions_count} sessões · entrada ${fmtTokens(p.input_tokens + p.cache_write_tokens)} · saída ${fmtTokens(p.output_tokens)}${
                                p.cache_read_tokens > 0 ? ` · cache ${fmtTokens(p.cache_read_tokens)}` : ''
                              }`}
                        </div>
                        {/* Clean horizontal usage vs savings bar */}
                        <div
                          style={{
                            marginTop: 7,
                            height: 6,
                            borderRadius: 99,
                            background: 'var(--eq-subtle)',
                            overflow: 'hidden',
                            display: 'flex',
                            maxWidth: 360,
                          }}
                        >
                          {totalScale > 0 && (
                            <>
                              <div
                                style={{
                                  width: `${Math.max(usedPct, p.billable_tokens > 0 ? 3 : 0)}%`,
                                  background: isLocal ? 'var(--eq-green)' : 'var(--eq-blue)',
                                  opacity: isLocal ? 0.9 : 0.72,
                                }}
                              />
                              {!isLocal && p.tokens_saved > 0 && (
                                <div
                                  style={{
                                    width: `${Math.max(savedPct, 3)}%`,
                                    background: 'var(--eq-green)',
                                  }}
                                />
                              )}
                            </>
                          )}
                        </div>
                      </div>
                    </div>

                    <div
                      style={{
                        display: 'flex',
                        flexDirection: 'column',
                        alignItems: 'flex-end',
                        gap: 4,
                        flexShrink: 0,
                      }}
                    >
                      <div style={{ fontSize: 14, fontWeight: 600, color: 'var(--eq-ink-1)' }}>
                        {fmtTokens(p.billable_tokens)}{' '}
                        <span style={{ fontSize: 11.5, fontWeight: 400, color: 'var(--eq-ink-3)' }}>
                          {isLocal ? 'tok grátis' : 'tok novos'}
                        </span>
                      </div>
                      {isLocal ? (
                        <span className="eq-pill green" style={{ fontSize: 11.5, padding: '2px 8px' }}>
                          R$ 0,00
                        </span>
                      ) : p.tokens_saved > 0 ? (
                        <span className="eq-pill green" style={{ fontSize: 11.5, padding: '2px 8px' }}>
                          ~{fmtTokens(p.tokens_saved)} poupados
                          {p.work_orders_offloaded > 0 ? ` · ${p.work_orders_offloaded} WO` : ''}
                        </span>
                      ) : (
                        <span className="eq-pill gray" style={{ fontSize: 11.5, padding: '2px 8px' }}>
                          Sem offload ainda
                        </span>
                      )}
                    </div>
                  </div>
                );
              })}
            </div>
          </>
        ) : (
          <div className="eq-empty" style={{ padding: '24px 0' }}>
            Lendo telemetria local das suas IAs…
          </div>
        )}
      </section>

      {/* Card 2: Smart Local Queue & Anti-Crash Memory Guard */}
      {queue && (
        <section className="eq-card">
          <div className="eq-card-head">
            <div>
              <h2 className="eq-section-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                <ShieldCheck size={17} color="var(--eq-green)" />
                Fila local e proteção do PC
              </h2>
              <p className="eq-section-desc">
                Quando Claude, Codex e Antigravity delegam juntos, a fila organiza a GPU e protege a memória para nunca travar o computador.
              </p>
            </div>
            <span className={`eq-pill ${pressurePill.cls}`}>{pressurePill.text}</span>
          </div>

          <div className="eq-settings-group">
            <div className="eq-settings-row">
              <div style={{ minWidth: 0 }}>
                <div className="eq-row-name">{queue.summary_pt}</div>
                <div className="eq-row-hint">
                  RAM livre: {(queue.ram_free_mb / 1024).toFixed(1)} GB de{' '}
                  {(queue.ram_total_mb / 1024).toFixed(1)} GB
                  {queue.vram_total_mb
                    ? ` · VRAM livre: ${((queue.vram_free_mb ?? 0) / 1024).toFixed(1)} GB de ${(
                        queue.vram_total_mb / 1024
                      ).toFixed(1)} GB`
                    : ''}
                  {' · '}Piso anti-crash: {(queue.min_free_ram_mb / 1024).toFixed(0)} GB RAM livre.
                </div>
              </div>
              <div className="eq-seg">
                <button
                  type="button"
                  className={`eq-seg-btn ${queue.max_concurrent === 1 ? 'active' : ''}`}
                  disabled={savingQueue}
                  onClick={() => handleQueueLimit(1)}
                >
                  1 por vez (Suave)
                </button>
                <button
                  type="button"
                  className={`eq-seg-btn ${queue.max_concurrent >= 2 ? 'active' : ''}`}
                  disabled={savingQueue}
                  onClick={() => handleQueueLimit(2)}
                >
                  2 simultâneos
                </button>
              </div>
            </div>
          </div>
        </section>
      )}

      {/* Card 3: Seamless Cross-Provider Session Handoff ("Passagem de Bastão") */}
      <section className="eq-card">
        <div className="eq-card-head">
          <div>
            <h2 className="eq-section-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
              <Layers size={17} color="var(--eq-blue)" />
              Passagem de bastão entre IAs
            </h2>
            <p className="eq-section-desc">
              Acabou o limite no Codex ou Claude, ou quer dividir o trabalho em paralelo? Passe a sessão em 1 clique — funciona mesmo se a IA anterior travou sem cota.
            </p>
          </div>
          <span className="eq-pill blue">{sessions.length} sessões recentes</span>
        </div>

        {/* Newly generated handoff confirmation with 1-click copy buttons */}
        {freshHandoff && (
          <div
            style={{
              background: '#eef8f1',
              border: '1px solid rgba(52, 199, 89, 0.35)',
              borderRadius: 14,
              padding: '14px 16px',
              marginBottom: 14,
            }}
          >
            <div
              style={{
                display: 'flex',
                alignItems: 'center',
                justifyContent: 'space-between',
                gap: 10,
                flexWrap: 'wrap',
              }}
            >
              <div>
                <div style={{ fontSize: 13.5, fontWeight: 600, color: '#1b6e32' }}>
                  Bastão {freshHandoff.id} pronto ({freshHandoff.source_provider} →{' '}
                  {freshHandoff.target_provider})
                </div>
                <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', marginTop: 2 }}>
                  {freshHandoff.project} · branch {freshHandoff.git_branch ?? '—'} · salvo na memória compartilhada.
                </div>
              </div>
              <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                <button
                  type="button"
                  className="eq-btn primary sm"
                  onClick={() =>
                    copyText(
                      shortResumeCmd(freshHandoff.id),
                      'Comando de 1 linha copiado! Cole na outra IA para continuar.'
                    )
                  }
                >
                  <Copy size={13} /> Copiar comando 1-linha
                </button>
                <button
                  type="button"
                  className="eq-btn soft sm"
                  onClick={() =>
                    copyText(
                      freshHandoff.resume_prompt,
                      'Pacote completo copiado! Funciona em qualquer chat.'
                    )
                  }
                >
                  <Copy size={13} /> Copiar pacote completo
                </button>
              </div>
            </div>
          </div>
        )}

        {/* Active & recent discovered sessions */}
        {sessions.length > 0 ? (
          <div className="eq-settings-group">
            {sessions.slice(0, 6).map((s) => {
              const meta = PROVIDER_META[s.provider] ?? {
                letter: '?',
                cls: 'gemini',
                name: s.provider,
              };
              const isSelected = selectedSessionId === s.id;
              return (
                <div key={s.id} style={{ borderBottom: '1px solid var(--eq-border)' }}>
                  <div className="eq-settings-row" style={{ borderBottom: 'none' }}>
                    <div className="eq-row-left" style={{ flex: 1, minWidth: 0 }}>
                      <div className={`eq-app-badge ${meta.cls}`}>{meta.letter}</div>
                      <div style={{ minWidth: 0, flex: 1 }}>
                        <div style={{ display: 'flex', alignItems: 'center', gap: 7, flexWrap: 'wrap' }}>
                          <span className="eq-row-name">{s.project}</span>
                          {s.git_branch && (
                            <span className="eq-pill gray" style={{ fontSize: 11, padding: '1px 7px' }}>
                              <GitBranch size={11} /> {s.git_branch}
                            </span>
                          )}
                          {s.is_active_now && (
                            <span className="eq-pill green" style={{ fontSize: 11, padding: '1px 7px' }}>
                              ● Agora
                            </span>
                          )}
                          {s.dirty_files_count > 0 && (
                            <span className="eq-pill amber" style={{ fontSize: 11, padding: '1px 7px' }}>
                              {s.dirty_files_count} arq. alterados
                            </span>
                          )}
                        </div>
                        <div
                          className="eq-row-hint"
                          style={{
                            overflow: 'hidden',
                            textOverflow: 'ellipsis',
                            whiteSpace: 'nowrap',
                          }}
                        >
                          {s.title}
                        </div>
                        <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)', marginTop: 2 }}>
                          {meta.name} · {fmtTime(s.last_active_at)}
                          {s.billable_tokens > 0 ? ` · ${fmtTokens(s.billable_tokens)} tok` : ''}
                          {s.is_worktree ? ' · worktree isolado' : ''}
                        </div>
                      </div>
                    </div>

                    <button
                      type="button"
                      className={`eq-btn ${isSelected ? 'soft' : 'primary'} sm`}
                      onClick={() => {
                        if (isSelected) {
                          setSelectedSessionId(null);
                        } else {
                          setSelectedSessionId(s.id);
                          setTargetProvider(s.provider === 'codex' ? 'claude' : s.provider === 'claude' ? 'gemini' : 'claude');
                        }
                      }}
                    >
                      {isSelected ? 'Cancelar' : 'Passar bastão'} {!isSelected && <ArrowRight size={13} />}
                    </button>
                  </div>

                  {isSelected && (
                    <div
                      style={{
                        padding: '12px 16px 16px',
                        background: 'var(--eq-subtle)',
                        display: 'flex',
                        flexDirection: 'column',
                        gap: 10,
                      }}
                    >
                      <div
                        style={{
                          display: 'flex',
                          alignItems: 'center',
                          justifyContent: 'space-between',
                          gap: 10,
                          flexWrap: 'wrap',
                        }}
                      >
                        <span style={{ fontSize: 12.5, fontWeight: 500, color: 'var(--eq-ink-2)' }}>
                          Continuar em qual IA?
                        </span>
                        <div className="eq-seg">
                          {TARGET_OPTIONS.map((opt) => (
                            <button
                              key={opt.id}
                              type="button"
                              className={`eq-seg-btn ${targetProvider === opt.id ? 'active' : ''}`}
                              onClick={() => setTargetProvider(opt.id)}
                            >
                              {opt.label}
                            </button>
                          ))}
                        </div>
                      </div>

                      <input
                        className="eq-input"
                        placeholder="Nota opcional do próximo passo (deixe vazio para o Equinox preencher pelo git e log)…"
                        value={nextStepNote}
                        onChange={(e) => setNextStepNote(e.target.value)}
                      />

                      <div
                        style={{
                          display: 'flex',
                          alignItems: 'center',
                          justifyContent: 'space-between',
                          gap: 10,
                          flexWrap: 'wrap',
                        }}
                      >
                        <label
                          style={{
                            display: 'inline-flex',
                            alignItems: 'center',
                            gap: 7,
                            fontSize: 12.5,
                            color: 'var(--eq-ink-2)',
                            cursor: 'pointer',
                          }}
                        >
                          <input
                            type="checkbox"
                            checked={autoWipCommit}
                            onChange={(e) => setAutoWipCommit(e.target.checked)}
                          />
                          Salvar commit WIP seguro antes de passar (opcional)
                        </label>
                        <button
                          type="button"
                          className="eq-btn primary sm"
                          disabled={capturing}
                          onClick={() => handleCapture(s)}
                        >
                          {capturing ? 'Empacotando contexto…' : 'Gerar passagem de bastão'}
                        </button>
                      </div>
                    </div>
                  )}
                </div>
              );
            })}
          </div>
        ) : (
          <div className="eq-empty" style={{ padding: '20px 0' }}>
            Nenhuma sessão recente encontrada ainda nos logs locais.
          </div>
        )}

        {/* Pending & Recent Handoffs Ready to Resume */}
        {handoffs.length > 0 && (
          <div style={{ marginTop: 16 }}>
            <div
              style={{
                fontSize: 12.5,
                fontWeight: 600,
                color: 'var(--eq-ink-2)',
                marginBottom: 8,
              }}
            >
              Bastões salvos e prontos para continuar
            </div>
            <div className="eq-settings-group">
              {handoffs.slice(0, 6).map((h) => (
                <div key={h.id} className="eq-settings-row">
                  <div style={{ minWidth: 0, flex: 1 }}>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 7, flexWrap: 'wrap' }}>
                      <span className="eq-pill blue" style={{ fontSize: 11, padding: '1px 8px' }}>
                        {h.source_provider} → {h.claimed_by ?? h.target_provider}
                      </span>
                      <span className="eq-row-name">{h.title}</span>
                      <span
                        className={`eq-pill ${
                          h.status === 'ready'
                            ? 'green'
                            : h.status === 'claimed'
                              ? 'blue'
                              : 'gray'
                        }`}
                        style={{ fontSize: 11, padding: '1px 7px' }}
                      >
                        {h.status === 'ready'
                          ? 'Pronto'
                          : h.status === 'claimed'
                            ? `Assumido (${h.claimed_by ?? 'IA'})`
                            : 'Concluído'}
                      </span>
                    </div>
                    <div className="eq-row-hint">
                      {h.project} · {h.git_branch ?? '—'} · {h.id} · {fmtTime(h.created_at)}
                    </div>
                  </div>
                  <div style={{ display: 'flex', gap: 6, flexShrink: 0 }}>
                    <button
                      type="button"
                      className="eq-btn soft sm"
                      onClick={() =>
                        copyText(
                          shortResumeCmd(h.id),
                          `Comando 1-linha do bastão ${h.id} copiado!`
                        )
                      }
                      title="Copiar comando 1-linha (MCP)"
                    >
                      <Copy size={12} /> 1-linha
                    </button>
                    <button
                      type="button"
                      className="eq-btn soft sm"
                      onClick={() =>
                        copyText(h.resume_prompt, `Resumo completo de ${h.id} copiado!`)
                      }
                      title="Copiar pacote completo"
                    >
                      Completo
                    </button>
                    {h.status !== 'completed' && (
                      <button
                        type="button"
                        className="eq-btn soft sm"
                        onClick={async () => {
                          await api.handoffComplete(h.id);
                          onToast(`Bastão ${h.id} marcado como concluído.`);
                          loadAll(days);
                        }}
                        title="Marcar como concluído"
                      >
                        <Check size={12} />
                      </button>
                    )}
                    <button
                      type="button"
                      className="eq-btn soft sm"
                      onClick={async () => {
                        await api.handoffDelete(h.id);
                        loadAll(days);
                      }}
                      title="Remover"
                    >
                      <Trash2 size={12} />
                    </button>
                  </div>
                </div>
              ))}
            </div>
          </div>
        )}
      </section>
    </>
  );
}
