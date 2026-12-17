import { useEffect, useState } from 'react';
import { Copy, Gauge, Play, Radio, RefreshCw, Send, ShieldCheck, X } from 'lucide-react';
import { ActiveEconomyStatus, api, fmtTime, MasterRelayStatus, SpawnedSession } from '../api';

interface Props {
  refreshTick: number;
  defaultRepos: { name: string; path: string }[];
  onToast: (msg: string) => void;
}

const TARGETS = [
  { id: 'gemini' as const, label: 'Antigravity', defaultModel: 'gemini-4-neon-xhigh' },
  { id: 'codex' as const, label: 'Codex', defaultModel: 'gpt-6.3-astra' },
  { id: 'claude' as const, label: 'Claude', defaultModel: 'sonnet' },
  { id: 'local' as const, label: 'GPU Local ($0)', defaultModel: '' },
];

function sessTone(st: string): 'green' | 'blue' | 'amber' | 'red' | 'gray' {
  if (st === 'succeeded' || st === 'applied' || st === 'dispatched_to_app') return 'green';
  if (st === 'running') return 'blue';
  if (st === 'queued') return 'amber';
  if (st === 'failed') return 'red';
  return 'gray';
}

function sessLabel(st: string): string {
  switch (st) {
    case 'running':
      return 'Rodando';
    case 'queued':
      return 'Na fila Relay';
    case 'dispatched_to_app':
      return 'Aberta no App';
    case 'succeeded':
      return 'Concluída';
    case 'failed':
      return 'Falhou';
    default:
      return st;
  }
}

export function MasterRelayPanel({ refreshTick, defaultRepos, onToast }: Props) {
  const [status, setStatus] = useState<MasterRelayStatus | null>(null);
  const [economy, setEconomy] = useState<ActiveEconomyStatus | null>(null);
  const [modalOpen, setModalOpen] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);
  const [expanded, setExpanded] = useState<string | null>(null);

  const [target, setTarget] = useState<'gemini' | 'codex' | 'claude' | 'local'>('gemini');
  const [model, setModel] = useState('gemini-4-neon-xhigh');
  const [repoPath, setRepoPath] = useState('');
  const [title, setTitle] = useState('');
  const [prompt, setPrompt] = useState('');
  const [keepListening, setKeepListening] = useState(true);

  async function load() {
    try {
      const [s, ae] = await Promise.all([
        api.masterRelayStatus(),
        api.activeEconomyStatus().catch(() => null),
      ]);
      setStatus(s);
      if (ae) setEconomy(ae);
    } catch {
      /* ignore transient */
    }
  }

  useEffect(() => {
    void load();
  }, [refreshTick]);

  useEffect(() => {
    if (!repoPath && defaultRepos[0]?.path) {
      setRepoPath(defaultRepos[0].path);
    }
  }, [defaultRepos, repoPath]);

  async function handleToggleWatchdog() {
    if (!status) return;
    setBusy('toggle');
    try {
      const next = await api.masterToggleWatchdog(!status.auto_wake_enabled);
      setStatus(next);
      onToast(
        next.auto_wake_enabled
          ? 'Watchdog Proativo ativado — recados sem resposta acordam a IA alvo automaticamente.'
          : 'Watchdog Proativo pausado.'
      );
    } catch (e) {
      onToast(e instanceof Error ? e.message : 'Erro ao alternar Watchdog.');
    } finally {
      setBusy(null);
    }
  }

  async function handleToggleBenchmarkQuiet() {
    if (!status) return;
    const enteringQuiet = status.auto_wake_enabled || Boolean(economy?.shadow_copilot_enabled || economy?.enabled);
    setBusy('benchmark');
    try {
      const [nextMaster] = await Promise.all([
        api.masterToggleWatchdog(!enteringQuiet),
        api.activeEconomyConfig({
          enabled: !enteringQuiet,
          shadow_copilot_enabled: !enteringQuiet,
        }),
      ]);
      setStatus(nextMaster);
      const nextAe = await api.activeEconomyStatus().catch(() => null);
      if (nextAe) setEconomy(nextAe);
      onToast(
        enteringQuiet
          ? 'Modo Benchmark ativado — GPU local (Shadow Copilot) e Auto-Wake silenciados para medição limpa.'
          : 'Modo Benchmark encerrado — Shadow Copilot e Watchdog Proativo reativados.'
      );
    } catch (e) {
      onToast(e instanceof Error ? e.message : 'Erro ao alternar Modo Benchmark.');
    } finally {
      setBusy(null);
    }
  }

  async function handlePatrolNow() {
    setBusy('patrol');
    try {
      const next = await api.masterTriggerPatrol();
      setStatus(next);
      onToast(next.last_action_pt || 'Patrulha concluída — travas expiradas limpas e inbox sincronizada.');
    } catch (e) {
      onToast(e instanceof Error ? e.message : 'Erro na patrulha.');
    } finally {
      setBusy(null);
    }
  }

  async function handleCopyRelay() {
    if (!status?.antigravity_relay_prompt) return;
    try {
      await navigator.clipboard.writeText(status.antigravity_relay_prompt);
      onToast('Prompt do Antigravity Relay Daemon copiado! Cole em uma aba do Antigravity para acordar sessões sozinho.');
    } catch {
      onToast('Não foi possível copiar para a área de transferência.');
    }
  }

  async function handleSpawn(e: React.FormEvent) {
    e.preventDefault();
    if (!repoPath.trim() || !title.trim() || !prompt.trim()) {
      onToast('Preencha repositório, título e instruções da missão.');
      return;
    }
    setBusy('spawn');
    try {
      const res: SpawnedSession = await api.masterSpawnSession({
        target_provider: target,
        requested_by: 'dashboard',
        model: model.trim() || undefined,
        repo_path: repoPath.trim(),
        title: title.trim(),
        prompt: prompt.trim(),
        keep_listening: keepListening,
      });
      setModalOpen(false);
      setTitle('');
      setPrompt('');
      onToast(`Sessão ${res.id} despachada para ${res.target_provider.toUpperCase()} (${sessLabel(res.status)}).`);
      await load();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Falha ao despachar sessão.');
    } finally {
      setBusy(null);
    }
  }

  const ch = status?.channels;
  const benchmarkQuiet =
    status !== null &&
    !status.auto_wake_enabled &&
    economy !== null &&
    !economy.enabled &&
    !economy.shadow_copilot_enabled;

  return (
    <div className="st-panel">
      <div className="st-row" style={{ flexWrap: 'wrap', gap: 10 }}>
        <div className="st-row-left" style={{ minWidth: 220, flex: 1 }}>
          <div className="st-row-icon">
            <Radio size={14} color={benchmarkQuiet ? '#b45309' : status?.auto_wake_enabled ? '#15803d' : undefined} />
          </div>
          <div style={{ minWidth: 0 }}>
            <div className="st-row-title" style={{ display: 'flex', alignItems: 'center', gap: 7, flexWrap: 'wrap' }}>
              <span>Orquestrador Master &amp; Watchdog Proativo</span>
              {benchmarkQuiet ? (
                <span className="eq-pill amber" style={{ fontSize: 10.5 }}>
                  Modo Benchmark (GPU + Watchdog silenciados)
                </span>
              ) : (
                <span className={`eq-pill ${status?.auto_wake_enabled ? 'green' : 'gray'}`} style={{ fontSize: 10.5 }}>
                  {status?.auto_wake_enabled ? 'Auto-Wake ativo (45s)' : 'Pausado'}
                </span>
              )}
              {(status?.pending_dispatch_count ?? 0) > 0 && (
                <span className="eq-pill amber" style={{ fontSize: 10.5 }}>
                  {status?.pending_dispatch_count} na fila Relay
                </span>
              )}
              {(status?.expiring_soon_leases ?? 0) > 0 && (
                <span className="eq-pill amber" style={{ fontSize: 10.5 }}>
                  {status?.expiring_soon_leases} trava(s) expirando &lt;20m
                </span>
              )}
            </div>
            <div className="st-row-sub" style={{ marginTop: 2 }}>
              {status?.last_action_pt
                ? status.last_action_pt
                : 'Injeta recados urgentes no meio do turno (hooks), limpa travas expiradas e acorda IAs ociosas automaticamente.'}
            </div>
          </div>
        </div>

        <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
          <button
            type="button"
            className="eq-btn ghost sm"
            disabled={busy !== null}
            onClick={handlePatrolNow}
            title="Rodar verificação proativa agora (travas + inbox + auto-wake)"
          >
            <RefreshCw size={12} /> Checar agora
          </button>
          <button
            type="button"
            className="eq-btn soft sm"
            disabled={busy !== null}
            onClick={handleToggleBenchmarkQuiet}
            title="Silencia GPU local (Shadow Copilot) + Watchdog Auto-Wake em 1 clique para benchmarks de FPS ou builds exclusivos"
          >
            <Gauge size={12} /> {benchmarkQuiet ? 'Sair do Benchmark' : 'Modo Benchmark'}
          </button>
          <button
            type="button"
            className="eq-btn soft sm"
            disabled={busy !== null}
            onClick={handleToggleWatchdog}
          >
            <ShieldCheck size={12} /> {status?.auto_wake_enabled ? 'Pausar Watchdog' : 'Ativar Watchdog'}
          </button>
          <button
            type="button"
            className="eq-btn primary sm"
            onClick={() => setModalOpen(true)}
          >
            <Play size={12} /> Abrir / Despachar Sessão
          </button>
        </div>
      </div>

      {/* Live Channels Strip */}
      {ch && (
        <div
          style={{
            padding: '8px 16px',
            borderTop: '1px solid var(--eq-line)',
            background: 'var(--eq-canvas)',
            display: 'flex',
            alignItems: 'center',
            justifyContent: 'space-between',
            gap: 8,
            flexWrap: 'wrap',
            fontSize: 11,
          }}
        >
          <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap', alignItems: 'center' }}>
            <span className={`eq-pill ${ch.claude_cli ? 'green' : 'gray'}`} style={{ fontSize: 10.5 }}>
              Claude CLI: {ch.claude_cli ? 'pronto' : 'ausente'}
            </span>
            <span className={`eq-pill ${ch.codex_cli ? 'green' : 'gray'}`} style={{ fontSize: 10.5 }}>
              Codex CLI: {ch.codex_cli ? 'pronto' : 'ausente'}
            </span>
            <span
              className={`eq-pill ${ch.agy_cli || ch.antigravity_relay_online ? 'green' : 'amber'}`}
              style={{ fontSize: 10.5 }}
              title={
                ch.agy_cli
                  ? 'Antigravity CLI (agy) detectado no PATH'
                  : ch.antigravity_relay_online
                    ? 'Antigravity Relay Daemon conectado e ouvindo a fila'
                    : 'Instale `agy` CLI ou cole o prompt do Relay Daemon em 1 aba do Antigravity para auto-abertura 100% automática'
              }
            >
              Antigravity: {ch.agy_cli ? 'agy CLI pronto' : ch.antigravity_relay_online ? 'Relay online' : 'Fila App (ative Relay ou agy CLI)'}
            </span>
            <span style={{ color: 'var(--eq-ink-3)' }}>
              · {status?.auto_wakes_triggered ?? 0} auto-wake(s) · {status?.expired_leases_cleaned ?? 0} trava(s) limpa(s)
            </span>
          </div>
          {!ch.agy_cli && (
            <button
              type="button"
              className="eq-btn ghost sm"
              style={{ fontSize: 11, padding: '2px 8px' }}
              onClick={handleCopyRelay}
              title="Copia o comando para manter 1 aba Relay Daemon no Antigravity abrindo sessões automaticamente para Codex/Claude"
            >
              <Copy size={11} /> Copiar Relay Antigravity
            </button>
          )}
        </div>
      )}

      {/* Recent Spawned Cross-Provider Sessions */}
      {(status?.recent_sessions?.length ?? 0) > 0 && (
        <div>
          {status!.recent_sessions.slice(0, 5).map((s) => {
            const open = expanded === s.id;
            return (
              <div key={s.id} style={{ borderTop: '1px solid var(--eq-line)' }}>
                <div
                  className="st-row"
                  style={{ cursor: 'pointer', borderBottom: 'none' }}
                  onClick={() => setExpanded(open ? null : s.id)}
                >
                  <div style={{ minWidth: 0, flex: 1 }}>
                    <div className="st-row-title" style={{ fontSize: 12.5 }}>
                      {s.title}{' '}
                      <span style={{ fontWeight: 400, color: 'var(--eq-ink-3)', fontSize: 11.5 }}>
                        ({s.requested_by} → {s.target_provider}
                        {s.model ? `/${s.model}` : ''} · {s.project})
                      </span>
                    </div>
                    <div className="st-row-sub">
                      {s.mode} · {fmtTime(s.created_at)}
                      {s.external_session_id ? ` · id ${s.external_session_id.slice(0, 10)}` : ''}
                    </div>
                  </div>
                  <span className={`eq-pill ${sessTone(s.status)}`} style={{ fontSize: 10.5 }}>
                    {sessLabel(s.status)}
                  </span>
                </div>
                {open && (
                  <div style={{ padding: '0 16px 12px', fontSize: 11.5, color: 'var(--eq-ink-2)' }}>
                    <pre className="eq-code-box" style={{ maxHeight: 160, overflow: 'auto', margin: 0, fontSize: 11 }}>
                      {s.error || s.output_summary || s.prompt}
                    </pre>
                  </div>
                )}
              </div>
            );
          })}
        </div>
      )}

      {/* Master Dispatch Modal (cleanly hidden at rest!) */}
      {modalOpen && (
        <div className="eq-modal-backdrop" onClick={() => setModalOpen(false)}>
          <div className="eq-modal" style={{ maxWidth: 540 }} onClick={(e) => e.stopPropagation()}>
            <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginBottom: 12 }}>
              <div style={{ fontWeight: 600, fontSize: 15 }}>Orquestrador Master — Despachar Sessão</div>
              <button className="st-icon-btn" onClick={() => setModalOpen(false)}>
                <X size={14} />
              </button>
            </div>
            <form onSubmit={handleSpawn} style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
              <div>
                <div style={{ fontSize: 11.5, fontWeight: 600, marginBottom: 5 }}>Provedor alvo</div>
                <div className="eq-seg" style={{ width: '100%' }}>
                  {TARGETS.map((t) => (
                    <button
                      key={t.id}
                      type="button"
                      className={`eq-seg-btn ${target === t.id ? 'active' : ''}`}
                      onClick={() => {
                        setTarget(t.id);
                        setModel(t.defaultModel);
                      }}
                    >
                      {t.label}
                    </button>
                  ))}
                </div>
              </div>

              <div className="eq-grid-2">
                <div>
                  <label style={{ fontSize: 11.5, fontWeight: 600, display: 'block', marginBottom: 4 }}>Repositório</label>
                  <input
                    className="eq-input mono"
                    value={repoPath}
                    onChange={(e) => setRepoPath(e.target.value)}
                    placeholder="D:/Dev/games/Hearthbar"
                    list="eq-master-repos"
                  />
                  <datalist id="eq-master-repos">
                    {defaultRepos.map((r) => (
                      <option key={r.path} value={r.path}>{r.name}</option>
                    ))}
                  </datalist>
                </div>
                <div>
                  <label style={{ fontSize: 11.5, fontWeight: 600, display: 'block', marginBottom: 4 }}>Modelo (opcional)</label>
                  <input
                    className="eq-input mono"
                    value={model}
                    onChange={(e) => setModel(e.target.value)}
                    placeholder="sonnet / gpt-6.3-astra / gemini-4-neon-xhigh"
                  />
                </div>
              </div>

              <div>
                <label style={{ fontSize: 11.5, fontWeight: 600, display: 'block', marginBottom: 4 }}>Título da missão</label>
                <input
                  className="eq-input"
                  value={title}
                  onChange={(e) => setTitle(e.target.value)}
                  placeholder="Ex: Lote K — Áudio, Gráficos e HUD de Brasília"
                />
              </div>

              <div>
                <label style={{ fontSize: 11.5, fontWeight: 600, display: 'block', marginBottom: 4 }}>Instruções / Prompt</label>
                <textarea
                  className="eq-input"
                  rows={4}
                  value={prompt}
                  onChange={(e) => setPrompt(e.target.value)}
                  placeholder="Descreva a frente, arquivos permitidos/exclusões e critério de conclusão…"
                />
              </div>

              <label style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 12, cursor: 'pointer' }}>
                <input
                  type="checkbox"
                  checked={keepListening}
                  onChange={(e) => setKeepListening(e.target.checked)}
                />
                Modo contínuo / madrugada (instrui o agente a monitorar a inbox do Equinox e responder automaticamente)
              </label>

              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
                <button type="button" className="eq-btn soft" onClick={() => setModalOpen(false)}>
                  Cancelar
                </button>
                <button type="submit" className="eq-btn primary" disabled={busy === 'spawn'}>
                  <Send size={12} /> {busy === 'spawn' ? 'Despachando…' : 'Despachar agora'}
                </button>
              </div>
            </form>
          </div>
        </div>
      )}
    </div>
  );
}
