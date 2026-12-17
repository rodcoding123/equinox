import { lazy, Suspense, useEffect, useRef, useState } from 'react';
import {
  BookOpen,
  Brain,
  Check,
  Copy,
  Cpu,
  Plug,
  RefreshCw,
  Smartphone,
  Sparkles,
  Trash2,
  X,
} from 'lucide-react';
import {
  api,
  MemoryItem,
  RemoteStatus,
  SetupStatus,
  SsotRule,
} from '../api';
import { useFocusTrap } from '../hooks/useFocusTrap';
import { useLocale } from '../i18n';

const LocalModelExplorer = lazy(() =>
  import('./LocalModelExplorer').then((m) => ({ default: m.LocalModelExplorer }))
);

export type SettingsTab = 'connections' | 'local' | 'memory' | 'rules' | 'remote';

interface Props {
  initialTab: SettingsTab;
  setup: SetupStatus | null;
  onClose: () => void;
  onRefresh: () => void;
  onToast: (msg: string) => void;
}

export function StudioSettingsModal({
  initialTab,
  setup,
  onClose,
  onRefresh,
  onToast,
}: Props) {
  const { t } = useLocale();
  const modalRef = useRef<HTMLDivElement>(null);
  const [tab, setTab] = useState<SettingsTab>(initialTab);
  const [busy, setBusy] = useState<string | null>(null);

  useFocusTrap(modalRef, true, onClose);

  const [memories, setMemories] = useState<MemoryItem[]>([]);
  const [memQuery, setMemQuery] = useState('');
  const [newMemTitle, setNewMemTitle] = useState('');
  const [newMemBody, setNewMemBody] = useState('');

  const [rules, setRules] = useState<SsotRule[]>([]);
  const [newRuleTitle, setNewRuleTitle] = useState('');
  const [newRuleContent, setNewRuleContent] = useState('');

  const [remote, setRemote] = useState<RemoteStatus | null>(null);
  const memSeqRef = useRef(0);

  useEffect(() => {
    setTab(initialTab);
  }, [initialTab]);

  useEffect(() => {
    if (tab === 'memory') {
      const seq = ++memSeqRef.current;
      api
        .brainList({ q: memQuery || undefined })
        .then((r) => {
          if (seq === memSeqRef.current) setMemories(r.items);
        })
        .catch(() => {});
    } else if (tab === 'rules') {
      api.rulesList().then((r) => setRules(r.rules)).catch(() => {});
    } else if (tab === 'remote') {
      api.remoteStatus().then(setRemote).catch(() => {});
    }
  }, [tab, memQuery]);

  async function handleConnect(p: 'claude' | 'codex' | 'gemini') {
    setBusy(p);
    try {
      const r = await api.setupConnect(p);
      onToast(r.message);
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao conectar.');
    } finally {
      setBusy(null);
    }
  }

  const cliCheatsheet = `# Modo CLI-First (zero schema MCP no Turno 0):
equinox context --scope meu-projeto
equinox map .                    # gera .equinox/map.md (<150ms)
equinox symbol compute_ --repo . # pula direto para arquivo:linha
equinox wiki . --gpu             # compila .equinox/wiki/ na GPU ($0)
equinox review . --engine local  # cartão executivo de 3 bullets
equinox ombro
equinox filter -- git status`;

  return (
    <div className="st-backdrop center" onClick={onClose}>
      <div ref={modalRef} className="st-modal wide" role="dialog" aria-modal="true" aria-label={t('Ajustes do Equinox', 'Equinox Settings')} onClick={(e) => e.stopPropagation()}>
        <div className="st-drawer-head">
          <h3 className="st-drawer-title">{t('Ajustes do Equinox', 'Equinox Settings')}</h3>
          <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={onClose}><X size={14} /></button>
        </div>

        <div className="st-prefs-grid">
          <aside className="st-prefs-rail">
            {(
              [
                ['connections', t('Conexões', 'Connections'), Plug],
                ['local', t('GPU Local', 'Local GPU'), Cpu],
                ['memory', t('Memória', 'Memory'), Brain],
                ['rules', t('Regras', 'Rules'), BookOpen],
                ['remote', t('Celular (QR)', 'Mobile (QR)'), Smartphone],
              ] as const
            ).map(([id, label, Icon]) => (
              <button
                key={id}
                className={`st-prefs-tab ${tab === id ? 'active' : ''}`}
                onClick={() => setTab(id)}
              >
                <Icon size={14} /> {label}
              </button>
            ))}
          </aside>

          <div className="st-prefs-content">
            {/* TAB 1: CONNECTIONS & CLI-FIRST */}
            {tab === 'connections' && (
              <div style={{ display: 'flex', flexDirection: 'column', gap: 16 }}>
                <div className="st-panel">
                  {(
                    [
                      ['claude', 'Claude Code', setup?.claude_connected],
                      ['codex', 'OpenAI Codex', setup?.codex_connected],
                      ['gemini', 'Antigravity / Gemini', setup?.gemini_connected],
                    ] as const
                  ).map(([id, label, connected]) => (
                    <div key={id} className="st-row">
                      <div className="st-row-left">
                        <span className={`eq-dot ${connected ? 'green' : 'gray'}`} />
                        <div className="st-row-title">{label}</div>
                      </div>
                      <button
                        className={`eq-btn sm ${connected ? 'soft' : 'primary'}`}
                        disabled={busy === id}
                        onClick={() => handleConnect(id)}
                      >
                        {connected ? <><Check size={12} /> Conectado</> : 'Conectar'}
                      </button>
                    </div>
                  ))}
                </div>

                <div className="st-panel">
                  <div className="st-row">
                    <div>
                      <div className="st-row-title">Redirecionamento automático (Hooks)</div>
                      <div className="st-row-sub">Envia tarefas simples e filtros de terminal automaticamente para o seu PC.</div>
                    </div>
                    <button
                      className={`eq-switch ${setup?.enforce_hooks ? 'on' : ''}`}
                      onClick={async () => {
                        const r = await api.setupHooks(!(setup?.enforce_hooks ?? true));
                        onToast(r.message);
                        onRefresh();
                      }}
                    />
                  </div>

                  <div className="st-row">
                    <div>
                      <div className="st-row-title">Modo de economia</div>
                      <div className="st-row-sub">Define o quanto o Equinox prioriza sua GPU local.</div>
                    </div>
                    <div className="eq-seg">
                      {(['balanced', 'maximum'] as const).map((m) => (
                        <button
                          key={m}
                          className={`eq-seg-btn ${setup?.offload_mode === m ? 'active' : ''}`}
                          onClick={async () => {
                            const r = await api.setupOffloadMode(m);
                            onToast(r.message);
                            onRefresh();
                          }}
                        >
                          {m === 'balanced' ? 'Equilibrado' : 'Máximo'}
                        </button>
                      ))}
                    </div>
                  </div>

                  <div className="st-row">
                    <div>
                      <div className="st-row-title">Estilo de resposta (Modo Direto / Caveman)</div>
                      <div className="st-row-sub">Corta 40–65% de tokens de saída eliminando enrolação sem perder precisão técnica.</div>
                    </div>
                    <div className="eq-seg">
                      {(
                        [
                          ['off', 'Normal'],
                          ['direct', 'Direto'],
                          ['ultra', 'Ultra'],
                        ] as const
                      ).map(([m, lbl]) => (
                        <button
                          key={m}
                          className={`eq-seg-btn ${(setup?.terse_mode ?? 'direct') === m ? 'active' : ''}`}
                          onClick={async () => {
                            const r = await api.setupTerseMode(m);
                            onToast(r.message);
                            onRefresh();
                          }}
                        >
                          {lbl}
                        </button>
                      ))}
                    </div>
                  </div>

                  <div className="st-row">
                    <div>
                      <div className="st-row-title">Iniciar junto com o Windows</div>
                      <div className="st-row-sub">Mantém o hub silencioso sempre disponível.</div>
                    </div>
                    <button
                      className={`eq-switch ${setup?.autostart_enabled ? 'on' : ''}`}
                      onClick={async () => {
                        const r = await api.setupAutostart(!(setup?.autostart_enabled ?? false));
                        onToast(r.message);
                        onRefresh();
                      }}
                    />
                  </div>
                </div>

                <div>
                  <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', marginBottom: 6 }}>
                    <span className="st-section-label">Modo CLI-First (zero custo de schema)</span>
                    <button
                      className="eq-btn ghost sm"
                      onClick={async () => {
                        try {
                          if (!navigator.clipboard?.writeText) throw new Error('blocked');
                          await navigator.clipboard.writeText(cliCheatsheet);
                          onToast('Comandos CLI copiados.');
                        } catch {
                          onToast('Não foi possível copiar automaticamente.');
                        }
                      }}
                    >
                      <Copy size={12} /> Copiar
                    </button>
                  </div>
                  <pre className="eq-code-box">{cliCheatsheet}</pre>
                </div>
              </div>
            )}

            {/* TAB 2: LOCAL GPU INTELLIGENCE & HIDDEN-GEM EXPLORER (Lazy-split!) */}
            {tab === 'local' && (
              <Suspense
                fallback={
                  <div style={{ display: 'flex', flexDirection: 'column', gap: 12, padding: 8 }}>
                    <div className="eq-skeleton" style={{ height: 48, borderRadius: 12 }} />
                    <div className="eq-skeleton" style={{ height: 180, borderRadius: 12 }} />
                  </div>
                }
              >
                <LocalModelExplorer setup={setup} onRefresh={onRefresh} onToast={onToast} />
              </Suspense>
            )}

            {/* TAB 3: SHARED MEMORY */}
            {tab === 'memory' && (
              <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
                <div style={{ display: 'flex', gap: 8 }}>
                  <input
                    className="eq-input"
                    placeholder="Buscar na memória compartilhada…"
                    value={memQuery}
                    onChange={(e) => setMemQuery(e.target.value)}
                  />
                  <button
                    className="eq-btn soft sm"
                    onClick={async () => {
                      const r = await api.wikiAutoMem();
                      onToast(`Auto-Mem: ${r.sessions_ingested} sessões lidas, ${r.memories_created} aprendizado(s) salvo(s).`);
                      api.brainList().then((b) => setMemories(b.items)).catch(() => {});
                    }}
                  >
                    <Sparkles size={12} /> Capturar sessões
                  </button>
                  <button
                    className="eq-btn soft sm"
                    onClick={async () => {
                      const r = await api.brainConsolidate();
                      onToast(`${r.created.length} resumo(s) consolidado(s) na GPU.`);
                      api.brainList().then((b) => setMemories(b.items)).catch(() => {});
                    }}
                  >
                    Consolidar
                  </button>
                </div>

                <form
                  onSubmit={async (e) => {
                    e.preventDefault();
                    if (!newMemTitle.trim() || !newMemBody.trim()) return;
                    await api.brainCreate({
                      kind: 'decision',
                      scope: 'global',
                      title: newMemTitle.trim(),
                      content: newMemBody.trim(),
                      source_provider: 'user',
                      tags: [],
                      pinned: true,
                    });
                    setNewMemTitle('');
                    setNewMemBody('');
                    onToast('Nota salva na memória de todas as IAs.');
                    api.brainList().then((b) => setMemories(b.items)).catch(() => {});
                  }}
                  style={{ display: 'flex', gap: 8 }}
                >
                  <input className="eq-input" placeholder="Título rápido" value={newMemTitle} onChange={(e) => setNewMemTitle(e.target.value)} required />
                  <input className="eq-input" placeholder="Preferência ou decisão" value={newMemBody} onChange={(e) => setNewMemBody(e.target.value)} required />
                  <button className="eq-btn primary sm" type="submit">Salvar</button>
                </form>

                <div className="st-panel">
                  {memories.slice(0, 12).map((m) => (
                    <div key={m.id} className="st-row">
                      <div style={{ minWidth: 0 }}>
                        <div className="st-row-title">{m.title}</div>
                        <div className="st-row-sub">{m.scope} · {m.content.slice(0, 110)}</div>
                      </div>
                      <button
                        className="st-icon-btn"
                        onClick={async () => {
                          await api.brainDelete(m.id);
                          setMemories((prev) => prev.filter((x) => x.id !== m.id));
                        }}
                      >
                        <Trash2 size={13} />
                      </button>
                    </div>
                  ))}
                </div>
              </div>
            )}

            {/* TAB 4: UNIFIED RULES */}
            {tab === 'rules' && (
              <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
                <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                  <span style={{ fontSize: 13, color: 'var(--eq-ink-2)' }}>
                    Escreva 1 vez e sincronize para Claude, Codex e Antigravity.
                  </span>
                  <button
                    className="eq-btn soft sm"
                    onClick={async () => {
                      const r = await api.rulesSync();
                      onToast(r.message || 'Regras sincronizadas.');
                    }}
                  >
                    Sincronizar agora
                  </button>
                </div>

                <form
                  onSubmit={async (e) => {
                    e.preventDefault();
                    if (!newRuleTitle.trim() || !newRuleContent.trim()) return;
                    await api.ruleCreate({ title: newRuleTitle.trim(), content: newRuleContent.trim(), scope: 'global' });
                    setNewRuleTitle('');
                    setNewRuleContent('');
                    onToast('Regra adicionada.');
                    api.rulesList().then((r) => setRules(r.rules)).catch(() => {});
                  }}
                  style={{ display: 'flex', gap: 8 }}
                >
                  <input className="eq-input" placeholder="Nome da regra" value={newRuleTitle} onChange={(e) => setNewRuleTitle(e.target.value)} required />
                  <input className="eq-input" placeholder="Instrução curta" value={newRuleContent} onChange={(e) => setNewRuleContent(e.target.value)} required />
                  <button className="eq-btn primary sm" type="submit">Adicionar</button>
                </form>

                <div className="st-panel">
                  {rules.map((r) => (
                    <div key={r.id} className="st-row">
                      <div className="st-row-left">
                        <button
                          className={`eq-switch ${r.enabled ? 'on' : ''}`}
                          onClick={async () => {
                            await api.ruleToggle(r.id, !r.enabled);
                            api.rulesList().then((res) => setRules(res.rules)).catch(() => {});
                          }}
                        />
                        <div>
                          <div className="st-row-title">{r.title}</div>
                          <div className="st-row-sub">{r.content}</div>
                        </div>
                      </div>
                      <button
                        className="st-icon-btn"
                        onClick={async () => {
                          await api.ruleDelete(r.id);
                          setRules((prev) => prev.filter((x) => x.id !== r.id));
                        }}
                      >
                        <Trash2 size={13} />
                      </button>
                    </div>
                  ))}
                </div>
              </div>
            )}

            {/* TAB 5: EQUINOX REMOTE (MOBILE PWA + QR CODE / TAILSCALE) */}
            {tab === 'remote' && (
              <div style={{ display: 'flex', flexDirection: 'column', gap: 16 }}>
                <div className="st-panel">
                  <div className="st-row">
                    <div>
                      <div className="st-row-title">Acesso remoto no celular (PWA)</div>
                      <div className="st-row-sub">
                        {remote?.hint_pt || 'Pareie seu iPhone ou Android por QR Code na rede Wi-Fi ou Tailscale.'}
                      </div>
                    </div>
                    <button
                      className={`eq-switch ${remote?.enabled ? 'on' : ''}`}
                      onClick={async () => {
                        const next = await api.remoteConfig({ enabled: !(remote?.enabled ?? false) });
                        setRemote(next);
                        onToast(next.enabled ? 'Acesso remoto ativado.' : 'Acesso remoto desativado.');
                      }}
                    />
                  </div>
                  <div className="st-row">
                    <div>
                      <div className="st-row-title">Alertas nativos do Ombro</div>
                      <div className="st-row-sub">Notificação discreta no Windows quando um agente travar esperando você.</div>
                    </div>
                    <button
                      className={`eq-switch ${remote?.ombro_notifications ? 'on' : ''}`}
                      onClick={async () => {
                        const next = await api.remoteConfig({
                          ombro_notifications: !(remote?.ombro_notifications ?? true),
                        });
                        setRemote(next);
                      }}
                    />
                  </div>
                </div>

                {remote && (
                  <div
                    className="st-panel-pad"
                    style={{
                      display: 'grid',
                      gridTemplateColumns: '196px 1fr',
                      gap: 20,
                      alignItems: 'center',
                    }}
                  >
                    <div
                      className="st-qr-box"
                      style={{
                        width: 196,
                        height: 196,
                        padding: 10,
                        borderRadius: 12,
                        border: '1px solid var(--eq-line)',
                        background: '#ffffff',
                        display: 'grid',
                        placeItems: 'center',
                      }}
                      dangerouslySetInnerHTML={{ __html: remote.qr_svg }}
                    />
                    <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                      <div>
                        <div className="st-section-label">PIN de pareamento</div>
                        <div className="mono" style={{ fontSize: 28, fontWeight: 700, letterSpacing: '0.16em', marginTop: 2 }}>
                          {remote.pin}
                        </div>
                      </div>
                      <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)' }}>
                        <div>
                          URL: <span className="mono">{remote.preferred_url}</span>
                        </div>
                        {remote.tailscale_ip && (
                          <div style={{ color: 'var(--eq-green)', marginTop: 2 }}>
                            Tailscale detectado ({remote.tailscale_ip})
                          </div>
                        )}
                      </div>
                      <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                        <button
                          className="eq-btn soft sm"
                          onClick={async () => {
                            try {
                              if (!navigator.clipboard?.writeText) throw new Error('blocked');
                              await navigator.clipboard.writeText(remote.pair_url);
                              onToast('Link de pareamento copiado.');
                            } catch {
                              onToast('Não foi possível copiar o link automaticamente.');
                            }
                          }}
                        >
                          <Copy size={12} /> Copiar link
                        </button>
                        <button
                          className="eq-btn soft sm"
                          onClick={async () => {
                            const next = await api.remoteRotate();
                            setRemote(next);
                            onToast('Novo PIN e token gerados.');
                          }}
                        >
                          <RefreshCw size={12} /> Novo PIN
                        </button>
                      </div>
                    </div>
                  </div>
                )}
              </div>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
