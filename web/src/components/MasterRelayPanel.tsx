import { useEffect, useRef, useState } from 'react';
import { Copy, Gauge, Play, Radio, RefreshCw, Send, ShieldCheck, X } from 'lucide-react';
import { ActiveEconomyStatus, api, fmtTime, MasterRelayStatus, SpawnedSession } from '../api';
import { useFocusTrap } from '../hooks/useFocusTrap';
import { useLocale } from '../i18n';
import { platformSubmitShortcut } from '../selectors';

interface Props {
  refreshTick: number;
  defaultRepos: { name: string; path: string }[];
  hideHeaderDispatchButton?: boolean;
  onToast: (msg: string) => void;
}

const TARGETS = [
  { id: 'gemini' as const, labelPt: 'Antigravity', labelEn: 'Antigravity', defaultModel: 'gemini-4-neon-xhigh' },
  { id: 'codex' as const, labelPt: 'Codex', labelEn: 'Codex', defaultModel: 'gpt-6.3-astra' },
  { id: 'claude' as const, labelPt: 'Claude', labelEn: 'Claude', defaultModel: 'sonnet' },
  { id: 'local' as const, labelPt: 'GPU Local ($0)', labelEn: 'Local GPU ($0)', defaultModel: '' },
];

function sessTone(st: string): 'green' | 'blue' | 'amber' | 'red' | 'gray' {
  if (st === 'succeeded' || st === 'applied' || st === 'dispatched_to_app') return 'green';
  if (st === 'running') return 'blue';
  if (st === 'queued') return 'amber';
  if (st === 'failed') return 'red';
  return 'gray';
}

function sessLabel(st: string, en: boolean): string {
  switch (st) {
    case 'running':
      return en ? 'Running' : 'Rodando';
    case 'queued':
      return en ? 'Queued in Relay' : 'Na fila Relay';
    case 'dispatched_to_app':
      return en ? 'Opened in App' : 'Aberta no App';
    case 'succeeded':
      return en ? 'Completed' : 'Concluída';
    case 'failed':
      return en ? 'Failed' : 'Falhou';
    default:
      return st;
  }
}

export function MasterRelayPanel({ refreshTick, defaultRepos, hideHeaderDispatchButton = false, onToast }: Props) {
  const { t, tn, locale } = useLocale();
  const isEn = locale === 'en';
  const modalRef = useRef<HTMLDivElement>(null);
  const [status, setStatus] = useState<MasterRelayStatus | null>(null);
  const [economy, setEconomy] = useState<ActiveEconomyStatus | null>(null);
  const [modalOpen, setModalOpen] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);
  const [expanded, setExpanded] = useState<string | null>(null);

  useFocusTrap(modalRef, modalOpen, () => setModalOpen(false));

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
          ? t('Watchdog Proativo ativado — recados sem resposta acordam a IA alvo automaticamente.', 'Proactive Watchdog enabled — unread notes wake target AIs automatically.')
          : t('Watchdog Proativo pausado.', 'Proactive Watchdog paused.')
      );
    } catch (e) {
      onToast(e instanceof Error ? e.message : t('Erro ao alternar Watchdog.', 'Failed to toggle Watchdog.'));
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
          ? t('Modo Benchmark ativado — revisão local automática e retomada automática pausadas para medição limpa.', 'Benchmark Mode enabled — automatic local review and auto-resume paused for clean measurements.')
          : t('Modo Benchmark encerrado — revisão local automática e monitoramento proativo reativados.', 'Benchmark Mode ended — automatic local review and proactive checks re-enabled.')
      );
    } catch (e) {
      onToast(e instanceof Error ? e.message : t('Erro ao alternar Modo Benchmark.', 'Failed to toggle Benchmark Mode.'));
    } finally {
      setBusy(null);
    }
  }

  async function handlePatrolNow() {
    setBusy('patrol');
    try {
      const next = await api.masterTriggerPatrol();
      setStatus(next);
      onToast(t(next.last_action_pt || 'Patrulha concluída — travas expiradas limpas e inbox sincronizada.', 'Patrol complete — expired leases cleaned and inbox synced.'));
    } catch (e) {
      onToast(e instanceof Error ? e.message : t('Erro na patrulha.', 'Patrol failed.'));
    } finally {
      setBusy(null);
    }
  }

  async function handleCopyRelay() {
    if (!status?.antigravity_relay_prompt) return;
    try {
      await navigator.clipboard.writeText(status.antigravity_relay_prompt);
      onToast(t('Prompt do Antigravity Relay Daemon copiado! Cole em uma aba do Antigravity para acordar sessões sozinho.', 'Antigravity Relay Daemon prompt copied! Paste in an Antigravity tab to auto-wake sessions.'));
    } catch {
      onToast(t('Não foi possível copiar para a área de transferência.', 'Could not copy to clipboard.'));
    }
  }

  async function handleSpawn(e: React.FormEvent) {
    e.preventDefault();
    if (!repoPath.trim() || !title.trim() || !prompt.trim()) {
      onToast(t('Preencha repositório, título e instruções da missão.', 'Fill in repository, title, and mission instructions.'));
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
      onToast(
        t(
          `Sessão ${res.id} despachada para ${res.target_provider.toUpperCase()} (${sessLabel(res.status, false)}).`,
          `Session ${res.id} dispatched to ${res.target_provider.toUpperCase()} (${sessLabel(res.status, true)}).`
        )
      );
      await load();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Falha ao despachar sessão.', 'Failed to dispatch session.'));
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
            <Radio size={14} color={benchmarkQuiet ? '#b45309' : status?.auto_wake_enabled ? 'var(--eq-green)' : undefined} />
          </div>
          <div style={{ minWidth: 0 }}>
            <div className="st-row-title" style={{ display: 'flex', alignItems: 'center', gap: 7, flexWrap: 'wrap' }}>
              <span>{t('Orquestrador Master & Watchdog Proativo', 'Master Orchestrator & Proactive Watchdog')}</span>
              {benchmarkQuiet ? (
                <span className="eq-pill amber" style={{ fontSize: 10.5 }}>
                  {t('Modo Benchmark (GPU + Watchdog silenciados)', 'Benchmark Mode (GPU + Watchdog silenced)')}
                </span>
              ) : (
                <span className={`eq-pill ${status?.auto_wake_enabled ? 'green' : 'gray'}`} style={{ fontSize: 10.5 }}>
                  {status?.auto_wake_enabled ? t('Auto-Wake ativo (45s)', 'Auto-Wake active (45s)') : t('Pausado', 'Paused')}
                </span>
              )}
              {(status?.pending_dispatch_count ?? 0) > 0 && (
                <span className="eq-pill amber" style={{ fontSize: 10.5 }}>
                  {status?.pending_dispatch_count} {t('na fila Relay', 'in Relay queue')}
                </span>
              )}
              {(status?.expiring_soon_leases ?? 0) > 0 && (
                <span className="eq-pill amber" style={{ fontSize: 10.5 }}>
                  {tn(
                    status?.expiring_soon_leases ?? 0,
                    ['trava expirando <20m', 'travas expirando <20m'],
                    ['lease expiring <20m', 'leases expiring <20m']
                  )}
                </span>
              )}
            </div>
            <div className="st-row-sub" style={{ marginTop: 2 }}>
              {status?.last_action_pt
                ? isEn
                  ? status.last_action_pt
                      .replace(/Patrulha concluída/gi, 'Patrol complete')
                      .replace(/travas expiradas limpas/gi, 'expired leases cleared')
                      .replace(/inbox sincronizada/gi, 'inbox synced')
                      .replace(/Watchdog/gi, 'Watchdog')
                      .replace(/nenhuma pendência/gi, 'no pending items')
                  : status.last_action_pt
                : t(
                    'Injeta recados urgentes no meio do turno (hooks), limpa travas expiradas e acorda IAs ociosas automaticamente.',
                    'Injects urgent cross-AI messages mid-turn via hooks, clears expired locks, and auto-wakes idle AIs.'
                  )}
            </div>
          </div>
        </div>

        <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
          <button
            type="button"
            className="eq-btn ghost sm"
            disabled={busy !== null}
            onClick={handlePatrolNow}
            title={t('Rodar verificação proativa agora (travas + inbox + auto-wake)', 'Run proactive check now (leases + inbox + auto-wake)')}
          >
            <RefreshCw size={12} /> {t('Checar agora', 'Check now')}
          </button>
          <button
            type="button"
            className="eq-btn soft sm"
            disabled={busy !== null}
            onClick={handleToggleBenchmarkQuiet}
            title={t('Pausa a revisão local automática e retomadas em 1 clique para benchmarks de FPS ou builds exclusivos', 'Pause automatic local review and auto-resume in 1 click for exclusive builds or benchmarks')}
          >
            <Gauge size={12} /> {benchmarkQuiet ? t('Sair do Benchmark', 'Exit Benchmark') : t('Modo Benchmark', 'Benchmark Mode')}
          </button>
          <button
            type="button"
            className="eq-btn soft sm"
            disabled={busy !== null}
            onClick={handleToggleWatchdog}
          >
            <ShieldCheck size={12} /> {status?.auto_wake_enabled ? t('Pausar Watchdog', 'Pause Watchdog') : t('Ativar Watchdog', 'Enable Watchdog')}
          </button>
          {!hideHeaderDispatchButton && (
            <button
              type="button"
              className="eq-btn primary sm"
              onClick={() => setModalOpen(true)}
            >
              <Play size={12} /> {t('Abrir / Despachar Sessão', 'Open / Dispatch Session')}
            </button>
          )}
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
              Claude CLI: {ch.claude_cli ? t('pronto', 'ready') : t('ausente', 'missing')}
            </span>
            <span className={`eq-pill ${ch.codex_cli ? 'green' : 'gray'}`} style={{ fontSize: 10.5 }}>
              Codex CLI: {ch.codex_cli ? t('pronto', 'ready') : t('ausente', 'missing')}
            </span>
            <span
              className={`eq-pill ${ch.agy_cli || ch.antigravity_relay_online ? 'green' : 'amber'}`}
              style={{ fontSize: 10.5 }}
              title={
                ch.agy_cli
                  ? t('Antigravity CLI (agy) detectado no PATH', 'Antigravity CLI (agy) detected on PATH')
                  : ch.antigravity_relay_online
                    ? t('Antigravity Relay Daemon conectado e ouvindo a fila', 'Antigravity Relay Daemon connected and polling queue')
                    : t('Instale `agy` CLI ou cole o prompt do Relay Daemon em 1 aba do Antigravity para auto-abertura 100% automática', 'Install `agy` CLI or paste the Relay Daemon prompt in an Antigravity tab for automatic session waking')
              }
            >
              Antigravity: {ch.agy_cli ? t('agy CLI pronto', 'agy CLI ready') : ch.antigravity_relay_online ? 'Relay online' : t('Fila App (ative Relay ou agy CLI)', 'App Queue (enable Relay or agy CLI)')}
            </span>
            <span style={{ color: 'var(--eq-ink-3)' }}>
              · {tn(status?.auto_wakes_triggered ?? 0, ['auto-wake', 'auto-wakes'], ['auto-wake', 'auto-wakes'])} ·{' '}
              {tn(
                status?.expired_leases_cleaned ?? 0,
                ['trava limpa', 'travas limpas'],
                ['expired lease cleared', 'expired leases cleared']
              )}
            </span>
          </div>
          {!ch.agy_cli && (
            <button
              type="button"
              className="eq-btn ghost sm"
              style={{ fontSize: 11, padding: '2px 8px' }}
              onClick={handleCopyRelay}
              title={t('Copia o comando para manter 1 aba Relay Daemon no Antigravity abrindo sessões automaticamente para Codex/Claude', 'Copy the prompt to keep an Antigravity Relay Daemon tab waking sessions automatically')}
            >
              <Copy size={11} /> {t('Copiar Relay Antigravity', 'Copy Antigravity Relay')}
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
                    {sessLabel(s.status, isEn)}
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
        <div className="st-backdrop center" onClick={() => setModalOpen(false)}>
          <div ref={modalRef} className="st-modal" role="dialog" aria-modal="true" aria-label={t('Orquestrador Master — Despachar Sessão', 'Master Orchestrator — Dispatch Session')} style={{ maxWidth: 540, padding: 20 }} onClick={(e) => e.stopPropagation()}>
            <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginBottom: 12 }}>
              <div style={{ fontWeight: 600, fontSize: 15 }}>{t('Orquestrador Master — Despachar Sessão', 'Master Orchestrator — Dispatch Session')}</div>
              <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setModalOpen(false)}>
                <X size={14} />
              </button>
            </div>
            <form
              onSubmit={handleSpawn}
              onKeyDown={(e) => {
                if ((e.metaKey || e.ctrlKey) && e.key === 'Enter' && busy !== 'spawn') {
                  e.preventDefault();
                  e.currentTarget.requestSubmit();
                }
              }}
              style={{ display: 'flex', flexDirection: 'column', gap: 10 }}
            >
              <div>
                <div style={{ fontSize: 11.5, fontWeight: 600, marginBottom: 5 }}>{t('Provedor alvo', 'Target provider')}</div>
                <div className="eq-seg" style={{ width: '100%' }}>
                  {TARGETS.map((tgt) => (
                    <button
                      key={tgt.id}
                      type="button"
                      className={`eq-seg-btn ${target === tgt.id ? 'active' : ''}`}
                      onClick={() => {
                        setTarget(tgt.id);
                        setModel(tgt.defaultModel);
                      }}
                    >
                      {isEn ? tgt.labelEn : tgt.labelPt}
                    </button>
                  ))}
                </div>
              </div>

              <div className="eq-grid-2">
                <div>
                  <label style={{ fontSize: 11.5, fontWeight: 600, display: 'block', marginBottom: 4 }}>{t('Repositório', 'Repository')}</label>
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
                  <label style={{ fontSize: 11.5, fontWeight: 600, display: 'block', marginBottom: 4 }}>{t('Modelo (opcional)', 'Model (optional)')}</label>
                  <input
                    className="eq-input mono"
                    value={model}
                    onChange={(e) => setModel(e.target.value)}
                    placeholder="sonnet / gpt-6.3-astra / gemini-4-neon-xhigh"
                  />
                </div>
              </div>

              <div>
                <label style={{ fontSize: 11.5, fontWeight: 600, display: 'block', marginBottom: 4 }}>{t('Título da missão', 'Mission title')}</label>
                <input
                  className="eq-input"
                  value={title}
                  onChange={(e) => setTitle(e.target.value)}
                  placeholder={t('Ex: Lote K — Áudio, Gráficos e HUD', 'e.g. Wave K — Audio, Graphics & HUD')}
                />
              </div>

              <div>
                <label style={{ fontSize: 11.5, fontWeight: 600, display: 'block', marginBottom: 4 }}>{t('Instruções / Prompt', 'Instructions / Prompt')}</label>
                <textarea
                  className="eq-input"
                  rows={4}
                  value={prompt}
                  onChange={(e) => setPrompt(e.target.value)}
                  placeholder={t('Descreva a frente, arquivos permitidos/exclusões e critério de conclusão…', 'Describe the track, allowed/excluded files, and definition of done…')}
                />
              </div>

              <label style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 12, cursor: 'pointer' }}>
                <input
                  type="checkbox"
                  checked={keepListening}
                  onChange={(e) => setKeepListening(e.target.checked)}
                />
                {t('Modo contínuo / madrugada (instrui o agente a monitorar a inbox do Equinox e responder automaticamente)', 'Continuous / overnight mode (instructs the agent to monitor Equinox inbox and respond automatically)')}
              </label>

              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
                <button type="button" className="eq-btn soft" onClick={() => setModalOpen(false)}>
                  {t('Cancelar', 'Cancel')}
                </button>
                <button type="submit" className="eq-btn primary" disabled={busy === 'spawn'}>
                  <Send size={12} />{' '}
                  {busy === 'spawn'
                    ? t('Despachando…', 'Dispatching…')
                    : t(`Despachar agora (${platformSubmitShortcut()})`, `Dispatch now (${platformSubmitShortcut()})`)}
                </button>
              </div>
            </form>
          </div>
        </div>
      )}
    </div>
  );
}
