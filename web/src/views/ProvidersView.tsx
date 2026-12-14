import { useEffect, useState } from 'react';
import {
  Check,
  ChevronDown,
  ChevronRight,
  Copy,
  Cpu,
  Download,
  Power,
  Sparkles,
  Star,
  Trash2,
} from 'lucide-react';
import {
  api,
  CatalogResponse,
  fmtModelName,
  LocalEngineConfig,
  ModelRecommendation,
  ProvidersPayload,
  SetupStatus,
} from '../api';

interface Props {
  setup: SetupStatus | null;
  refreshTick: number;
  onRefresh: () => void;
  onToast: (msg: string) => void;
}

const USE_CASES = [
  { id: 'coding', label: 'Código e Agentes' },
  { id: 'balanced', label: 'Uso Geral e Rotinas' },
  { id: 'fast', label: 'Leve e Rápido' },
] as const;

export function ProvidersView({ setup, refreshTick, onRefresh, onToast }: Props) {
  const [data, setData] = useState<ProvidersPayload | null>(null);
  const [catalog, setCatalog] = useState<CatalogResponse | null>(null);
  const [useCase, setUseCase] = useState<'coding' | 'balanced' | 'fast'>('coding');
  const [form, setForm] = useState<LocalEngineConfig | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [testReply, setTestReply] = useState<string | null>(null);
  const [showAdvanced, setShowAdvanced] = useState(false);
  const [showAllModels, setShowAllModels] = useState(false);
  const [confirmRemoveId, setConfirmRemoveId] = useState<string | null>(null);

  async function load(uc = useCase) {
    try {
      const [prov, cat] = await Promise.all([api.providers(), api.modelsRecommend(uc)]);
      setData(prov);
      setCatalog(cat);
      setForm(prov.local_engine_config);
    } catch {
      // ignore transient
    }
  }

  useEffect(() => {
    load(useCase);
  }, [refreshTick, useCase]);

  // Smooth polling while a model download is running
  useEffect(() => {
    if (setup?.install_job.state !== 'running') return;
    const t = setInterval(onRefresh, 1500);
    return () => clearInterval(t);
  }, [setup?.install_job.state, onRefresh]);

  async function handleConnect(provider: 'claude' | 'codex' | 'gemini') {
    setBusy(provider);
    try {
      const res = await api.setupConnect(provider);
      onToast(res.message);
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao conectar.');
    } finally {
      setBusy(null);
    }
  }

  async function handleInstallModel(m: ModelRecommendation) {
    setBusy(m.id);
    try {
      const res = await api.setupInstallModel(m.id);
      if (res.state === 'done') {
        onToast(res.message);
      } else {
        onToast(`Baixando ${m.name} em segundo plano…`);
      }
      onRefresh();
      await load(useCase);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Não foi possível instalar o modelo.');
    } finally {
      setBusy(null);
    }
  }

  async function handleTestLocal() {
    setBusy('test');
    setTestReply(null);
    try {
      const res = await api.setupTestLocal();
      setTestReply(`${res.reply}  (${res.model} · ${res.latency_ms} ms)`);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'IA local não respondeu.');
    } finally {
      setBusy(null);
    }
  }

  async function handleUnload() {
    setBusy('unload');
    try {
      await api.localUnload();
      onToast('Memória da placa de vídeo liberada.');
      onRefresh();
      await load(useCase);
    } finally {
      setBusy(null);
    }
  }

  async function handleSaveAdvanced(e: React.FormEvent) {
    e.preventDefault();
    if (!form) return;
    setBusy('save');
    try {
      await api.updateLocalConfig(form);
      onToast('Configurações salvas.');
      onRefresh();
      await load(useCase);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao salvar.');
    } finally {
      setBusy(null);
    }
  }

  async function copy(text: string) {
    try {
      await navigator.clipboard.writeText(text);
      onToast('Copiado!');
    } catch {
      onToast('Selecione e copie o texto manualmente.');
    }
  }

  if (!data || !form || !catalog) {
    return <div className="eq-empty">Analisando seu computador e suas IAs…</div>;
  }

  const gpu = data.hardware.gpu;
  const localReady = setup?.local_ready ?? data.engine.status === 'ready';
  const job = setup?.install_job;

  // Build unified "Installed on this PC" list so downloaded models NEVER disappear when switching filters
  const installedList: {
    id: string;
    name: string;
    engineLabel: string;
    sizeGb?: number;
    active: boolean;
  }[] = [];

  for (const m of catalog.models) {
    if (m.already_installed || m.active) {
      installedList.push({
        id: m.id,
        name: m.name,
        engineLabel: m.install_method === 'llama_server_qwen4' ? 'llama-server CUDA (sob demanda)' : 'Ollama',
        sizeGb: m.size_gb,
        active: m.active,
      });
    }
  }
  for (const om of setup?.ollama_models ?? []) {
    const alreadyInCatalog = installedList.some(
      (x) => x.id === om || om.startsWith(`${x.id}:`)
    );
    if (!alreadyInCatalog) {
      const isActive =
        data.local_engine_config.endpoint.includes('11434') &&
        (data.engine.active_model === om || data.local_engine_config.model === om);
      installedList.push({
        id: om,
        name: om,
        engineLabel: 'Ollama (já instalado neste PC)',
        active: isActive,
      });
    }
  }

  const visibleModels = showAllModels ? catalog.models : catalog.models.slice(0, 4);

  async function handleSelectInstalled(id: string, name: string) {
    setBusy(id);
    setConfirmRemoveId(null);
    try {
      const res = await api.setupInstallModel(id);
      onToast(res.message || `${name} ativado!`);
      onRefresh();
      await load(useCase);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Não foi possível ativar o modelo.');
    } finally {
      setBusy(null);
    }
  }

  async function handleUninstallInstalled(id: string, name: string) {
    setBusy(`rm:${id}`);
    setConfirmRemoveId(null);
    try {
      const res = await api.setupUninstallModel(id);
      onToast(res.message || `${name} desinstalado.`);
      onRefresh();
      await load(useCase);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Não foi possível desinstalar o modelo.');
    } finally {
      setBusy(null);
    }
  }

  return (
    <div>
      <div className="eq-hero">
        <div>
          <h1 className="eq-title">Minhas IAs</h1>
          <p className="eq-subtitle">
            O Equinox escolhe o melhor modelo local para o seu computador e conecta todas as suas
            assinaturas.
          </p>
        </div>
      </div>

      {/* Block 1: Smart Hardware-Matched Local Model Picker */}
      <section className="eq-card">
        <div className="eq-card-head">
          <div>
            <h2 className="eq-section-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
              <Cpu size={18} color="var(--eq-green)" />
              IA Local (Grátis no seu PC)
            </h2>
            <p className="eq-section-desc">
              {gpu
                ? `Detectamos ${gpu.name} (${Math.round(gpu.vram_total_mb / 1024)} GB VRAM) · ${Math.round(data.hardware.ram_total_mb / 1024)} GB RAM`
                : `${data.hardware.cpu_brand} · ${Math.round(data.hardware.ram_total_mb / 1024)} GB RAM`}
            </p>
          </div>
          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
            <span className={`eq-pill ${localReady ? 'green' : 'gray'}`}>
              {localReady
                ? `Ativa: ${fmtModelName(data.engine.active_model)}`
                : data.local_engine_config.model_path
                  ? `Em espera: ${fmtModelName(data.local_engine_config.model)}`
                  : 'Desligada'}
            </span>
            {(localReady || Boolean(data.local_engine_config.model_path)) && (
              <button
                className="eq-btn soft sm"
                disabled={busy === 'test'}
                onClick={handleTestLocal}
              >
                <Sparkles size={13} /> {busy === 'test' ? 'Testando…' : 'Testar'}
              </button>
            )}
          </div>
        </div>

        {/* Always-visible Installed Models section */}
        {installedList.length > 0 && (
          <div style={{ marginBottom: 20 }}>
            <div
              style={{
                fontSize: 12.5,
                fontWeight: 600,
                color: 'var(--eq-ink-2)',
                marginBottom: 8,
              }}
            >
              Instalados no seu PC ({installedList.length})
            </div>
            <div className="eq-settings-group">
              {installedList.map((inst) => (
                <div
                  key={inst.id}
                  className="eq-settings-row"
                  style={inst.active ? { background: 'rgba(30, 142, 62, 0.045)' } : undefined}
                >
                  <div style={{ minWidth: 0 }}>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                      <span className="eq-row-name">{inst.name}</span>
                      <span className="eq-pill gray">{inst.engineLabel}</span>
                      {inst.sizeGb ? (
                        <span style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                          ~{inst.sizeGb.toFixed(0)} GB
                        </span>
                      ) : null}
                    </div>
                  </div>
                  <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexShrink: 0 }}>
                    {confirmRemoveId === inst.id ? (
                      <>
                        <span style={{ fontSize: 12, color: 'var(--eq-red)', fontWeight: 500 }}>
                          Apagar do disco?
                        </span>
                        <button
                          className="eq-btn sm"
                          style={{
                            background: 'var(--eq-red)',
                            color: '#fff',
                            borderColor: 'var(--eq-red)',
                          }}
                          disabled={busy !== null}
                          onClick={() => handleUninstallInstalled(inst.id, inst.name)}
                        >
                          {busy === `rm:${inst.id}` ? 'Removendo…' : 'Confirmar'}
                        </button>
                        <button
                          className="eq-btn soft sm"
                          disabled={busy !== null}
                          onClick={() => setConfirmRemoveId(null)}
                        >
                          Cancelar
                        </button>
                      </>
                    ) : (
                      <>
                        {inst.active ? (
                          <span className="eq-pill green">
                            <Check size={14} /> Em uso
                          </span>
                        ) : (
                          <button
                            className="eq-btn primary sm"
                            disabled={busy !== null}
                            onClick={() => handleSelectInstalled(inst.id, inst.name)}
                          >
                            {busy === inst.id ? 'Trocando…' : 'Usar este'}
                          </button>
                        )}
                        <button
                          type="button"
                          className="eq-btn soft sm"
                          disabled={busy !== null || job?.state === 'running'}
                          onClick={() => setConfirmRemoveId(inst.id)}
                          title={`Desinstalar ${inst.name} do disco`}
                          style={{ color: 'var(--eq-ink-2)' }}
                        >
                          <Trash2 size={13} />
                          Remover
                        </button>
                      </>
                    )}
                  </div>
                </div>
              ))}
            </div>
          </div>
        )}

        {/* Use-case goal selector */}
        <div
          style={{
            display: 'flex',
            alignItems: 'center',
            justifyContent: 'space-between',
            gap: 12,
            flexWrap: 'wrap',
            marginBottom: 16,
          }}
        >
          <span style={{ fontSize: 13.5, fontWeight: 500, color: 'var(--eq-ink-2)' }}>
            Qual vai ser seu uso principal?
          </span>
          <div className="eq-seg">
            {USE_CASES.map((u) => (
              <button
                key={u.id}
                type="button"
                className={`eq-seg-btn ${useCase === u.id ? 'active' : ''}`}
                onClick={() => setUseCase(u.id)}
              >
                {u.label}
              </button>
            ))}
          </div>
        </div>

        {/* Live download progress bar */}
        {job && job.state !== 'idle' && (
          <div
            style={{
              background: job.state === 'error' ? 'var(--eq-red-bg)' : 'var(--eq-subtle)',
              borderRadius: 12,
              padding: 16,
              marginBottom: 16,
            }}
          >
            <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: 8 }}>
              <strong style={{ color: job.state === 'error' ? 'var(--eq-red)' : 'var(--eq-ink-1)' }}>
                {job.step}
              </strong>
              {job.state !== 'error' && <span className="mono">{job.percent}%</span>}
            </div>
            {job.state !== 'error' && (
              <div className="eq-progress-track">
                <div className="eq-progress-fill" style={{ width: `${job.percent}%` }} />
              </div>
            )}
            <div style={{ fontSize: 13, color: 'var(--eq-ink-2)', marginTop: 8 }}>{job.message}</div>
          </div>
        )}

        {/* Ranked Models for THIS Hardware */}
        <div className="eq-settings-group">
          {visibleModels.map((m) => (
            <div
              key={m.id}
              className="eq-settings-row"
              style={m.recommended ? { background: 'rgba(0, 113, 227, 0.035)' } : undefined}
            >
              <div style={{ minWidth: 0, flex: 1 }}>
                <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                  <span className="eq-row-name">{m.name}</span>
                  {m.recommended && (
                    <span className="eq-pill blue">
                      <Star size={12} /> Recomendado pro seu PC
                    </span>
                  )}
                  <span
                    className={`eq-pill ${
                      m.fit === 'ideal'
                        ? 'green'
                        : m.fit === 'good'
                          ? 'gray'
                          : m.fit === 'tight'
                            ? 'amber'
                            : 'red'
                    }`}
                  >
                    {m.fit_label}
                  </span>
                </div>
                <div className="eq-row-hint" style={{ marginTop: 4 }}>
                  {m.reason}
                </div>

                {m.benchmarks && m.benchmarks.length > 0 && (
                  <div className="eq-bm-grid">
                    {m.benchmarks.map((b) => (
                      <div key={`${m.id}-${b.label}`} className="eq-bm-item" title={`${b.label}: ${b.display} (${b.benchmark})`}>
                        <div className="eq-bm-head">
                          <span className="eq-bm-label">{b.label}</span>
                          <span className="eq-bm-val">{b.display}</span>
                        </div>
                        <div className="eq-bm-track">
                          <div
                            className={`eq-bm-bar ${b.score >= 72 ? 'high' : b.score >= 45 ? 'mid' : 'low'}`}
                            style={{ width: `${Math.max(6, Math.min(100, b.score))}%` }}
                          />
                        </div>
                        <span className="eq-bm-sub">{b.benchmark}</span>
                      </div>
                    ))}
                  </div>
                )}

                <div
                  style={{
                    display: 'flex',
                    gap: 12,
                    marginTop: 8,
                    fontSize: 12,
                    color: 'var(--eq-ink-3)',
                    flexWrap: 'wrap',
                  }}
                >
                  <span>Tamanho: ~{m.size_gb} GB</span>
                  <span>·</span>
                  <span>Velocidade: {m.speed_hint}</span>
                  {m.highlights.map((h) => (
                    <span key={h}>· {h}</span>
                  ))}
                </div>
              </div>

              <div style={{ flexShrink: 0 }}>
                {m.active ? (
                  <span className="eq-pill green">
                    <Check size={14} /> Em uso
                  </span>
                ) : (
                  <button
                    className={`eq-btn sm ${m.recommended || m.already_installed ? 'primary' : ''}`}
                    disabled={busy !== null || job?.state === 'running' || m.fit === 'too_heavy'}
                    onClick={() => handleInstallModel(m)}
                  >
                    {m.already_installed ? (
                      <>
                        <Check size={13} /> Usar este
                      </>
                    ) : (
                      <>
                        <Download size={13} /> Instalar
                      </>
                    )}
                  </button>
                )}
              </div>
            </div>
          ))}
        </div>

        <div
          style={{
            display: 'flex',
            justifyContent: 'space-between',
            alignItems: 'center',
            marginTop: 12,
            flexWrap: 'wrap',
            gap: 8,
          }}
        >
          <button
            type="button"
            className="eq-disclosure-btn"
            onClick={() => setShowAllModels((v) => !v)}
          >
            {showAllModels ? <ChevronDown size={15} /> : <ChevronRight size={15} />}
            {showAllModels
              ? 'Mostrar só os melhores pro seu PC'
              : `Ver todos os ${catalog.models.length} modelos do catálogo`}
          </button>

          {data.engine.managed_pid && (
            <button className="eq-btn soft sm" onClick={handleUnload} disabled={busy === 'unload'}>
              <Power size={13} /> Liberar placa de vídeo
            </button>
          )}
        </div>

        {testReply && (
          <div className="eq-output-box" style={{ marginTop: 14 }}>
            <strong>Resposta da sua IA Local:</strong> {testReply}
          </div>
        )}
      </section>

      {/* Block 2: Cloud Subscriptions */}
      <section className="eq-card">
        <div className="eq-card-head">
          <div>
            <h2 className="eq-section-title">Suas assinaturas conectadas</h2>
            <p className="eq-section-desc">
              Um clique configura tudo automaticamente para elas conversarem entre si.
            </p>
          </div>
        </div>

        <div className="eq-settings-group">
          <div className="eq-settings-row">
            <div className="eq-row-left">
              <div className="eq-app-badge claude">C</div>
              <div>
                <div className="eq-row-name">Claude (Code e Desktop)</div>
                <div className="eq-row-hint">
                  {setup?.claude_connected
                    ? 'Conectado ao Equinox.'
                    : setup?.claude_installed
                      ? 'Pronto para conectar em 1 clique.'
                      : 'Não instalado neste computador.'}
                </div>
              </div>
            </div>
            {setup?.claude_connected ? (
              <span className="eq-pill green">
                <Check size={14} /> Conectado
              </span>
            ) : (
              <button
                className="eq-btn primary sm"
                disabled={!setup?.claude_installed || busy === 'claude'}
                onClick={() => handleConnect('claude')}
              >
                {busy === 'claude' ? 'Conectando…' : 'Conectar'}
              </button>
            )}
          </div>

          <div className="eq-settings-row">
            <div className="eq-row-left">
              <div className="eq-app-badge codex">O</div>
              <div>
                <div className="eq-row-name">Codex</div>
                <div className="eq-row-hint">
                  {setup?.codex_connected
                    ? 'Conectado ao Equinox.'
                    : setup?.codex_installed
                      ? 'Pronto para conectar em 1 clique.'
                      : 'Não instalado neste computador.'}
                </div>
              </div>
            </div>
            {setup?.codex_connected ? (
              <span className="eq-pill green">
                <Check size={14} /> Conectado
              </span>
            ) : (
              <button
                className="eq-btn primary sm"
                disabled={!setup?.codex_installed || busy === 'codex'}
                onClick={() => handleConnect('codex')}
              >
                {busy === 'codex' ? 'Conectando…' : 'Conectar'}
              </button>
            )}
          </div>

          <div className="eq-settings-row">
            <div className="eq-row-left">
              <div className="eq-app-badge gemini">G</div>
              <div>
                <div className="eq-row-name">Antigravity / Gemini</div>
                <div className="eq-row-hint">
                  {setup?.gemini_connected
                    ? 'Conectado ao Equinox.'
                    : 'Clique para conectar o Equinox ao Antigravity.'}
                </div>
              </div>
            </div>
            {setup?.gemini_connected ? (
              <span className="eq-pill green">
                <Check size={14} /> Conectado
              </span>
            ) : (
              <button
                className="eq-btn primary sm"
                disabled={busy === 'gemini'}
                onClick={() => handleConnect('gemini')}
              >
                {busy === 'gemini' ? 'Conectando…' : 'Conectar'}
              </button>
            )}
          </div>
        </div>
      </section>

      {/* Block 3: System Preferences (Apple Settings Switches) */}
      <section className="eq-card">
        <div className="eq-card-head">
          <div>
            <h2 className="eq-section-title">Preferências automáticas</h2>
            <p className="eq-section-desc">
              Ajustes simples para o Equinox funcionar invisível no dia a dia.
            </p>
          </div>
        </div>
        <div className="eq-settings-group">
          <div className="eq-settings-row">
            <div>
              <div className="eq-row-name">Ensinar Claude, Codex e Gemini a delegar código</div>
              <div className="eq-row-hint">
                Adiciona um bloco curto nos arquivos de instruções globais (com backup automático)
                para eles sempre usarem sua memória e seu PC local.
              </div>
            </div>
            <button
              type="button"
              className={`eq-switch ${setup?.protocols_synced ? 'on' : ''}`}
              disabled={busy === 'protocols'}
              onClick={async () => {
                setBusy('protocols');
                try {
                  const res = await api.setupProtocols(!setup?.protocols_synced);
                  onToast(res.message);
                  onRefresh();
                } catch (err) {
                  onToast(err instanceof Error ? err.message : 'Erro ao atualizar instruções.');
                } finally {
                  setBusy(null);
                }
              }}
              aria-label="Ensinar IAs a delegar"
            />
          </div>

          <div className="eq-settings-row">
            <div>
              <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                <span className="eq-row-name">Modo de economia de tokens</span>
                {setup?.offload_skill_installed && (
                  <span className="eq-pill blue" style={{ fontSize: 11.5, padding: '2px 8px' }}>
                    Atalho /offload instalado
                  </span>
                )}
              </div>
              <div className="eq-row-hint">
                <strong>Equilibrado</strong> manda testes e lotes grandes pro PC local.{' '}
                <strong>Máximo</strong> força praticamente toda edição pro seu PC local (e você pode
                digitar <code>/offload</code> em qualquer chat já aberto).
              </div>
            </div>
            <div className="eq-seg">
              <button
                type="button"
                className={`eq-seg-btn ${setup?.offload_mode !== 'maximum' ? 'active' : ''}`}
                disabled={busy === 'offload_mode'}
                onClick={async () => {
                  setBusy('offload_mode');
                  try {
                    const res = await api.setupOffloadMode('balanced');
                    onToast(res.message);
                    onRefresh();
                  } catch (err) {
                    onToast(err instanceof Error ? err.message : 'Erro ao alterar modo.');
                  } finally {
                    setBusy(null);
                  }
                }}
              >
                Equilibrado
              </button>
              <button
                type="button"
                className={`eq-seg-btn ${setup?.offload_mode === 'maximum' ? 'active' : ''}`}
                disabled={busy === 'offload_mode'}
                onClick={async () => {
                  setBusy('offload_mode');
                  try {
                    const res = await api.setupOffloadMode('maximum');
                    onToast(res.message);
                    onRefresh();
                  } catch (err) {
                    onToast(err instanceof Error ? err.message : 'Erro ao alterar modo.');
                  } finally {
                    setBusy(null);
                  }
                }}
              >
                Máximo
              </button>
            </div>
          </div>

          <div className="eq-settings-row">
            <div>
              <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                <span className="eq-row-name">
                  Forçar delegação com Hooks (Claude, Codex e Antigravity)
                </span>
                {setup?.enforce_hooks && setup?.hooks_installed && (
                  <span className="eq-pill green" style={{ fontSize: 11.5, padding: '2px 8px' }}>
                    {setup.hooks_providers.length} IAs protegidas
                  </span>
                )}
              </div>
              <div className="eq-row-hint">
                Intercepta criações e edições de código (≥ 12 linhas) antes de gastarem tokens na
                nuvem e redireciona automaticamente para sua IA local. Libera sozinho em ajustes
                pequenos ou se a IA local falhar. (No Codex Desktop, ative 1 vez em Configurações →
                Hooks; no terminal CLI, use <code>/hooks</code>.)
              </div>
            </div>
            <button
              type="button"
              className={`eq-switch ${setup?.enforce_hooks && setup?.hooks_installed ? 'on' : ''}`}
              disabled={busy === 'hooks'}
              onClick={async () => {
                setBusy('hooks');
                try {
                  const next = !(setup?.enforce_hooks && setup?.hooks_installed);
                  const res = await api.setupHooks(next);
                  onToast(res.message);
                  onRefresh();
                } catch (err) {
                  onToast(err instanceof Error ? err.message : 'Erro ao atualizar hooks.');
                } finally {
                  setBusy(null);
                }
              }}
              aria-label="Forçar delegação com Hooks"
            />
          </div>

          <div className="eq-settings-row">
            <div>
              <div className="eq-row-name">Abrir silenciosamente junto com o computador</div>
              <div className="eq-row-hint">
                Mantém o Equinox pronto em segundo plano usando ~25 MB de RAM (sem janela de
                terminal).
              </div>
            </div>
            <button
              type="button"
              className={`eq-switch ${setup?.autostart_enabled ? 'on' : ''}`}
              disabled={busy === 'autostart'}
              onClick={async () => {
                setBusy('autostart');
                try {
                  const res = await api.setupAutostart(!setup?.autostart_enabled);
                  onToast(res.message);
                  onRefresh();
                } catch (err) {
                  onToast(err instanceof Error ? err.message : 'Erro ao configurar inicialização.');
                } finally {
                  setBusy(null);
                }
              }}
              aria-label="Abrir junto com o computador"
            />
          </div>

          <div className="eq-settings-row">
            <div>
              <div className="eq-row-name">Atalho na Área de Trabalho e Menu Iniciar</div>
              <div className="eq-row-hint">
                Cria um atalho para abrir o Equinox direto no navegador como um app normal, sem
                tela preta.
              </div>
            </div>
            <button
              type="button"
              className="eq-btn soft sm"
              disabled={busy === 'shortcut'}
              onClick={async () => {
                setBusy('shortcut');
                try {
                  const res = await api.setupShortcut();
                  onToast(res.message);
                } catch (err) {
                  onToast(err instanceof Error ? err.message : 'Erro ao criar atalho.');
                } finally {
                  setBusy(null);
                }
              }}
            >
              {busy === 'shortcut' ? 'Criando…' : 'Criar atalho'}
            </button>
          </div>
        </div>
      </section>

      {/* Hidden by default: Advanced settings */}
      <div style={{ marginTop: 8 }}>
        <button
          type="button"
          className="eq-disclosure-btn"
          onClick={() => setShowAdvanced((v) => !v)}
        >
          {showAdvanced ? <ChevronDown size={16} /> : <ChevronRight size={16} />}
          Opções avançadas (endpoint manual, caminhos .gguf e comandos)
        </button>

        {showAdvanced && (
          <div className="eq-card" style={{ marginTop: 10 }}>
            <form onSubmit={handleSaveAdvanced}>
              <h3 className="eq-section-title" style={{ marginBottom: 14 }}>
                Motor local personalizado
              </h3>
              <div className="eq-grid-2">
                <div className="eq-field">
                  <label className="eq-label">Endpoint (OpenAI-compatible)</label>
                  <input
                    className="eq-input mono"
                    value={form.endpoint}
                    onChange={(e) => setForm({ ...form, endpoint: e.target.value })}
                  />
                </div>
                <div className="eq-field">
                  <label className="eq-label">Nome do modelo</label>
                  <input
                    className="eq-input mono"
                    value={form.model}
                    onChange={(e) => setForm({ ...form, model: e.target.value })}
                  />
                </div>
                <div className="eq-field">
                  <label className="eq-label">Arquivo do modelo (.gguf)</label>
                  <input
                    className="eq-input mono"
                    placeholder="Opcional — usado com llama-server"
                    value={form.model_path ?? ''}
                    onChange={(e) => setForm({ ...form, model_path: e.target.value || null })}
                  />
                </div>
                <div className="eq-field">
                  <label className="eq-label">Tabela PLE / Engram (.gguf)</label>
                  <input
                    className="eq-input mono"
                    placeholder="Obrigatório para Qwen4-35B no llama-server"
                    value={form.ple_path ?? ''}
                    onChange={(e) => setForm({ ...form, ple_path: e.target.value || null })}
                  />
                </div>
              </div>
              <div style={{ display: 'flex', justifyContent: 'flex-end', marginBottom: 20 }}>
                <button className="eq-btn primary sm" type="submit" disabled={busy === 'save'}>
                  Salvar alterações
                </button>
              </div>
            </form>

            <div style={{ borderTop: '1px solid var(--eq-line)', paddingTop: 16 }}>
              <div
                style={{
                  display: 'flex',
                  justifyContent: 'space-between',
                  alignItems: 'center',
                  marginBottom: 8,
                }}
              >
                <span className="eq-label" style={{ margin: 0 }}>
                  Comando manual do llama-server (Qwen4-35B + PLE)
                </span>
                <button
                  type="button"
                  className="eq-btn soft sm"
                  onClick={() => copy(data.qwen4_bootstrap.llama_server_command)}
                >
                  <Copy size={12} /> Copiar
                </button>
              </div>
              <div className="eq-code-box">{data.qwen4_bootstrap.llama_server_command}</div>
            </div>
          </div>
        )}
      </div>
    </div>
  );
}
