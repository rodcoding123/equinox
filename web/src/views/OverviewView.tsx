import { useEffect, useState } from 'react';
import { Check, ChevronRight, Cpu, Download, Send, Sparkles, Star, Trash2, Wand2 } from 'lucide-react';
import {
  api,
  CatalogResponse,
  ChatMessage,
  fmtModelName,
  fmtTime,
  fmtTokens,
  OverviewPayload,
  SetupStatus,
} from '../api';
import { Tab } from '../App';
import { RelayMetricsPanel } from '../components/RelayMetricsPanel';

interface Props {
  overview: OverviewPayload;
  setup: SetupStatus;
  onNavigate: (tab: Tab) => void;
  onRefresh: () => void;
  onToast: (msg: string) => void;
}

export function OverviewView({ overview, setup, onNavigate, onRefresh, onToast }: Props) {
  const [connecting, setConnecting] = useState<string | null>(null);
  const [mode, setMode] = useState<'auto' | 'local' | 'claude' | 'codex' | 'gemini'>('auto');
  const [prompt, setPrompt] = useState('');
  const [messages, setMessages] = useState<ChatMessage[]>([]);
  const [asking, setAsking] = useState(false);
  const [catalog, setCatalog] = useState<CatalogResponse | null>(null);

  useEffect(() => {
    api.modelsRecommend('coding').then(setCatalog).catch(() => {});
    api.chatList().then((r) => setMessages(r.messages)).catch(() => {});
  }, [setup.active_local_model, setup.local_ready]);

  const topPick = catalog?.models.find((m) => m.recommended) ?? null;
  const hasStrongLocalActive = Boolean(catalog?.models.some((m) => m.active));

  const localAvailable = setup.local_ready || overview.engine.status === 'idle_unloaded' || hasStrongLocalActive;

  const connectedCount =
    (setup.claude_connected ? 1 : 0) +
    (setup.codex_connected ? 1 : 0) +
    (setup.gemini_connected ? 1 : 0) +
    (localAvailable ? 1 : 0);

  const allReady = setup.claude_connected && setup.codex_connected && localAvailable;

  async function handleConnect(provider: 'claude' | 'codex' | 'gemini') {
    setConnecting(provider);
    try {
      const res = await api.setupConnect(provider);
      onToast(res.message);
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Não foi possível conectar.');
    } finally {
      setConnecting(null);
    }
  }

  async function handleSyncProtocols() {
    setConnecting('protocols');
    try {
      const res = await api.setupProtocols(!setup.protocols_synced);
      onToast(res.message);
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao atualizar instruções.');
    } finally {
      setConnecting(null);
    }
  }

  async function handleOffloadMode(nextMode: 'balanced' | 'maximum') {
    setConnecting('offload_mode');
    try {
      const res = await api.setupOffloadMode(nextMode);
      onToast(res.message);
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao alterar modo de economia.');
    } finally {
      setConnecting(null);
    }
  }

  async function handleAsk(e: React.FormEvent) {
    e.preventDefault();
    if (!prompt.trim()) return;
    setAsking(true);
    try {
      const res = await api.chatSend({ mode, prompt: prompt.trim() });
      setMessages((prev) => [...prev, res.user_message, res.assistant_message]);
      setPrompt('');
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao enviar pedido.');
    } finally {
      setAsking(false);
    }
  }

  async function handleClearChat() {
    await api.chatClear();
    setMessages([]);
  }

  const gpuName = overview.hardware.gpu?.name ?? 'seu computador';

  return (
    <div>
      <div className="eq-hero">
        <div>
          <h1 className="eq-title">
            {allReady ? 'Tudo conectado e pronto.' : 'Vamos conectar suas IAs.'}
          </h1>
          <p className="eq-subtitle">
            Um só lugar para o Claude, Codex, Gemini e sua IA local compartilharem contexto e
            trabalharem juntos.
          </p>
        </div>
        <button className="eq-btn soft sm" onClick={() => onNavigate('insights')}>
          <Sparkles size={14} color="var(--eq-blue)" /> Ver Insights & Benchmark <ChevronRight size={14} />
        </button>
      </div>

      {/* Spotlight Auto-Router Hub Chat */}
      <section className="eq-card">
        <div className="eq-card-head">
          <div>
            <h2 className="eq-section-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
              <Sparkles size={17} color="var(--eq-blue)" />
              Conversar com o Equinox
            </h2>
            <p className="eq-section-desc">
              No modo <strong>Automático</strong>, tarefas simples rodam grátis no seu PC e só
              escalam para sua assinatura quando precisar.
            </p>
          </div>
          <div className="eq-seg">
            {(
              [
                ['auto', 'Automático'],
                ['local', 'Grátis no PC'],
                ['claude', 'Claude'],
                ['codex', 'Codex'],
                ['gemini', 'Gemini'],
              ] as const
            ).map(([id, label]) => (
              <button
                key={id}
                type="button"
                className={`eq-seg-btn ${mode === id ? 'active' : ''}`}
                onClick={() => setMode(id)}
              >
                {label}
              </button>
            ))}
          </div>
        </div>

        {messages.length > 0 && (
          <div
            style={{
              display: 'flex',
              flexDirection: 'column',
              gap: 10,
              marginBottom: 14,
              maxHeight: 340,
              overflowY: 'auto',
            }}
          >
            {messages.map((m) => (
              <div
                key={m.id}
                style={{
                  alignSelf: m.role === 'user' ? 'flex-end' : 'stretch',
                  maxWidth: m.role === 'user' ? '82%' : '100%',
                  background: m.role === 'user' ? 'var(--eq-blue)' : 'var(--eq-subtle)',
                  color: m.role === 'user' ? '#ffffff' : 'var(--eq-ink-1)',
                  borderRadius: 14,
                  padding: '11px 15px',
                  whiteSpace: 'pre-wrap',
                }}
              >
                {m.role !== 'user' && (
                  <div
                    style={{
                      display: 'flex',
                      alignItems: 'center',
                      justifyContent: 'space-between',
                      gap: 8,
                      marginBottom: 6,
                      flexWrap: 'wrap',
                    }}
                  >
                    <span
                      className={`eq-pill ${m.provider_used === 'local' ? 'green' : 'blue'}`}
                      style={{ fontSize: 11.5, padding: '2px 9px' }}
                    >
                      {m.provider_used === 'local' ? 'IA Local (Grátis)' : `Via ${m.provider_used}`}
                    </span>
                    <span style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                      {m.route_reason}
                      {m.frontier_tokens_saved > 0
                        ? ` · ~${fmtTokens(m.frontier_tokens_saved)} tok poupados`
                        : ''}
                    </span>
                  </div>
                )}
                <div style={{ fontSize: 13.5, lineHeight: 1.55 }}>{m.content}</div>
              </div>
            ))}
          </div>
        )}

        <form onSubmit={handleAsk} style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
          <textarea
            className="eq-textarea"
            rows={2}
            placeholder="Pergunte algo, peça um resumo, ou continue o que outra IA estava fazendo..."
            value={prompt}
            onChange={(e) => setPrompt(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) {
                handleAsk(e);
              }
            }}
          />
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
            {messages.length > 0 ? (
              <button type="button" className="eq-btn soft sm" onClick={handleClearChat}>
                <Trash2 size={12} /> Limpar conversa
              </button>
            ) : (
              <span style={{ fontSize: 12.5, color: 'var(--eq-ink-3)' }}>
                Ctrl + Enter para enviar · Memória compartilhada ativa
              </span>
            )}
            <button className="eq-btn primary" disabled={asking || !prompt.trim()}>
              <Send size={14} />
              {asking ? 'Processando…' : 'Enviar'}
            </button>
          </div>
        </form>
      </section>

      {/* 1-Click Guided Setup Card */}
      <section className="eq-card">
        <div className="eq-card-head">
          <div>
            <h2 className="eq-section-title">
              {allReady ? 'Suas conexões' : 'Primeiros passos (1 clique cada)'}
            </h2>
            <p className="eq-section-desc">
              {allReady
                ? 'Suas IAs já dividem a mesma memória e podem delegar trabalho para o seu PC.'
                : 'Sem terminal, sem copiar código. Clique em Conectar que o Equinox faz tudo sozinho.'}
            </p>
          </div>
          <span className={`eq-pill ${connectedCount >= 3 ? 'green' : 'blue'}`}>
            {connectedCount} de 4 prontas
          </span>
        </div>

        <div className="eq-settings-group">
          <div className="eq-settings-row">
            <div className="eq-row-left">
              <div className="eq-app-badge claude">C</div>
              <div>
                <div className="eq-row-name">Claude</div>
                <div className="eq-row-hint">
                  {setup.claude_connected
                    ? 'Conectado — enxerga sua memória e pode delegar tarefas pro PC.'
                    : setup.claude_installed
                      ? 'Encontrado neste PC. Clique para conectar automaticamente.'
                      : 'Não encontrado neste PC.'}
                </div>
              </div>
            </div>
            {setup.claude_connected ? (
              <span className="eq-pill green">
                <Check size={14} /> Conectado
              </span>
            ) : (
              <button
                className="eq-btn primary sm"
                disabled={!setup.claude_installed || connecting === 'claude'}
                onClick={() => handleConnect('claude')}
              >
                {connecting === 'claude' ? 'Conectando…' : 'Conectar'}
              </button>
            )}
          </div>

          <div className="eq-settings-row">
            <div className="eq-row-left">
              <div className="eq-app-badge codex">O</div>
              <div>
                <div className="eq-row-name">Codex</div>
                <div className="eq-row-hint">
                  {setup.codex_connected
                    ? 'Conectado — conversa com o Claude e usa sua IA local.'
                    : setup.codex_installed
                      ? 'Encontrado neste PC. Clique para conectar automaticamente.'
                      : 'Não encontrado neste PC.'}
                </div>
              </div>
            </div>
            {setup.codex_connected ? (
              <span className="eq-pill green">
                <Check size={14} /> Conectado
              </span>
            ) : (
              <button
                className="eq-btn primary sm"
                disabled={!setup.codex_installed || connecting === 'codex'}
                onClick={() => handleConnect('codex')}
              >
                {connecting === 'codex' ? 'Conectando…' : 'Conectar'}
              </button>
            )}
          </div>

          <div className="eq-settings-row">
            <div className="eq-row-left">
              <div className="eq-app-badge gemini">G</div>
              <div>
                <div className="eq-row-name">Antigravity / Gemini</div>
                <div className="eq-row-hint">
                  {setup.gemini_connected
                    ? 'Conectado — compartilha contexto com Claude e Codex.'
                    : 'Clique para adicionar o Equinox automaticamente ao Antigravity.'}
                </div>
              </div>
            </div>
            {setup.gemini_connected ? (
              <span className="eq-pill green">
                <Check size={14} /> Conectado
              </span>
            ) : (
              <button
                className="eq-btn primary sm"
                disabled={connecting === 'gemini'}
                onClick={() => handleConnect('gemini')}
              >
                {connecting === 'gemini' ? 'Conectando…' : 'Conectar'}
              </button>
            )}
          </div>

          {/* Local Free AI */}
          <div className="eq-settings-row">
            <div className="eq-row-left">
              <div className="eq-app-badge local">
                <Cpu size={18} />
              </div>
              <div>
                <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                  <span className="eq-row-name">IA Local (Grátis no seu PC)</span>
                  {topPick && !hasStrongLocalActive && (
                    <span className="eq-pill blue">
                      <Star size={11} /> Sugerido: {topPick.name}
                    </span>
                  )}
                </div>
                <div className="eq-row-hint">
                  {setup.install_job.state === 'running'
                    ? `${setup.install_job.step} (${setup.install_job.percent}%)`
                    : setup.local_ready
                      ? `Online agora com ${fmtModelName(setup.active_local_model)}.${
                          topPick && !hasStrongLocalActive
                            ? ` Para código na sua ${gpuName}, sugerimos ${topPick.name}.`
                            : ' Custo zero na sua placa de vídeo.'
                        }`
                      : hasStrongLocalActive
                        ? `${fmtModelName(setup.active_local_model)} instalado e pronto para carregar sob demanda (economizando VRAM).`
                        : `Use sua ${gpuName} sem gastar tokens das assinaturas.`}
                </div>
              </div>
            </div>
            <div style={{ display: 'flex', gap: 8 }}>
              {setup.install_job.state === 'running' ? (
                <button className="eq-btn soft sm" onClick={() => onNavigate('ais')}>
                  <Download size={13} /> {setup.install_job.percent}%
                </button>
              ) : (
                <button className="eq-btn soft sm" onClick={() => onNavigate('ais')}>
                  {setup.local_ready ? 'Trocar modelo' : 'Escolher modelo'}{' '}
                  <ChevronRight size={14} />
                </button>
              )}
            </div>
          </div>

          {/* Auto-Teach Protocol & Savings Mode Row */}
          <div className="eq-settings-row">
            <div className="eq-row-left">
              <div className="eq-app-badge gemini">
                <Wand2 size={17} />
              </div>
              <div>
                <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                  <span className="eq-row-name">Modo de economia (Delegação automática)</span>
                  {setup.enforce_hooks && setup.hooks_installed && (
                    <span className="eq-pill green" style={{ fontSize: 11.5, padding: '2px 8px' }}>
                      Hooks ativos ({setup.hooks_providers.length} IAs)
                    </span>
                  )}
                  {setup.offload_skill_installed && (
                    <span className="eq-pill blue" style={{ fontSize: 11.5, padding: '2px 8px' }}>
                      /offload pronto
                    </span>
                  )}
                </div>
                <div className="eq-row-hint">
                  {setup.protocols_synced
                    ? setup.offload_mode === 'maximum'
                      ? 'Economia Máxima ativa — quase todo código e teste vai pro seu PC local. Em chats já abertos, digite /offload.'
                      : 'Equilibrado ativo — arquitetura na nuvem e testes/lotes no PC local. Em chats já abertos, digite /offload.'
                    : 'Ativa as regras automáticas e o atalho /offload no Claude, Codex e Gemini para economizar até 85% dos tokens.'}
                </div>
              </div>
            </div>
            {setup.protocols_synced ? (
              <div className="eq-seg">
                <button
                  type="button"
                  className={`eq-seg-btn ${setup.offload_mode !== 'maximum' ? 'active' : ''}`}
                  disabled={connecting === 'offload_mode'}
                  onClick={() => handleOffloadMode('balanced')}
                >
                  Equilibrado
                </button>
                <button
                  type="button"
                  className={`eq-seg-btn ${setup.offload_mode === 'maximum' ? 'active' : ''}`}
                  disabled={connecting === 'offload_mode'}
                  onClick={() => handleOffloadMode('maximum')}
                >
                  Máximo
                </button>
              </div>
            ) : (
              <button
                className="eq-btn primary sm"
                disabled={connecting === 'protocols'}
                onClick={handleSyncProtocols}
              >
                {connecting === 'protocols' ? 'Ativando…' : 'Ativar agora'}
              </button>
            )}
          </div>
        </div>
      </section>

      {/* 3 Calm Summary Cards */}
      <div className="eq-stats-row">
        <div className="eq-stat-card">
          <div className="eq-stat-label">Tokens poupados</div>
          <div className="eq-stat-value">{fmtTokens(overview.stats?.frontier_tokens_saved ?? 0)}</div>
          <div className="eq-stat-foot">Economizados das suas assinaturas</div>
        </div>
        <div className="eq-stat-card" style={{ cursor: 'pointer' }} onClick={() => onNavigate('tasks')}>
          <div className="eq-stat-label">Rotinas automáticas</div>
          <div className="eq-stat-value">
            {overview.stats?.active_tasks ?? 0}{' '}
            <span style={{ fontSize: 15, fontWeight: 500, color: 'var(--eq-ink-3)' }}>
              de {overview.tasks.length}
            </span>
          </div>
          <div className="eq-stat-foot">Clique para ativar ou configurar</div>
        </div>
        <div className="eq-stat-card" style={{ cursor: 'pointer' }} onClick={() => onNavigate('memory')}>
          <div className="eq-stat-label">Notas na memória</div>
          <div className="eq-stat-value">{overview.stats?.memory_count ?? 0}</div>
          <div className="eq-stat-foot">Compartilhadas entre todas as IAs</div>
        </div>
      </div>

      {/* Per-Provider Token Metrics, Local Queue Health & Cross-Provider Session Handoff */}
      <RelayMetricsPanel overview={overview} onRefresh={onRefresh} onToast={onToast} />

      {/* Clean Recent Activity */}
      {overview.recent_events.length > 0 && (
        <section className="eq-card">
          <div className="eq-card-head">
            <h2 className="eq-section-title">Atividade recente</h2>
          </div>
          <div className="eq-settings-group">
            {overview.recent_events.slice(0, 5).map((ev) => (
              <div key={ev.id} className="eq-settings-row">
                <div style={{ minWidth: 0 }}>
                  <div className="eq-row-name">{ev.title}</div>
                  <div className="eq-row-hint">{ev.detail}</div>
                </div>
                <span className="eq-pill gray">{fmtTime(ev.created_at)}</span>
              </div>
            ))}
          </div>
        </section>
      )}
    </div>
  );
}
