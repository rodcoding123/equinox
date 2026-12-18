import { lazy, Suspense, useEffect, useMemo, useRef, useState } from 'react';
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
import { api, MemoryItem, RemoteStatus, SetupStatus, SsotRule } from '../api';
import type { ShowToastFn } from '../App';
import { useLocale } from '../i18n';
import { qrSvgToDataUri } from '../selectors';
import { Overlay } from './Overlay';

const LocalModelExplorer = lazy(() =>
  import('./LocalModelExplorer').then((m) => ({ default: m.LocalModelExplorer }))
);

export type SettingsTab = 'connections' | 'local' | 'memory' | 'rules' | 'remote';

interface Props {
  initialTab: SettingsTab;
  setup: SetupStatus | null;
  onClose: () => void;
  onRefresh: () => void;
  onToast: ShowToastFn;
}

export function StudioSettingsModal({
  initialTab,
  setup,
  onClose,
  onRefresh,
  onToast,
}: Props) {
  const { t, tn } = useLocale();
  const [tab, setTab] = useState<SettingsTab>(initialTab);
  const [busy, setBusy] = useState<string | null>(null);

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
      onToast(err instanceof Error ? err.message : t('Erro ao conectar.', 'Could not connect.'));
    } finally {
      setBusy(null);
    }
  }

  async function handleTerseMode(nextMode: 'off' | 'direct' | 'ultra') {
    const prevMode = (setup?.terse_mode ?? 'direct') as 'off' | 'direct' | 'ultra';
    await api.setupTerseMode(nextMode);
    onRefresh();
    onToast(
      t(
        'Atualizado em CLAUDE.md, AGENTS.md e GEMINI.md.',
        'Updated CLAUDE.md, AGENTS.md, and GEMINI.md.'
      ),
      nextMode !== 'off'
        ? {
            label: t('Desfazer', 'Undo'),
            onClick: async () => {
              await api.setupTerseMode(prevMode === nextMode ? 'off' : prevMode);
              onRefresh();
              onToast(t('Estilo de resposta restaurado.', 'Reply style restored.'));
            },
          }
        : undefined
    );
  }

  const qrImgSrc = useMemo(() => qrSvgToDataUri(remote?.qr_svg), [remote?.qr_svg]);

  const cliCheatsheet = t(
    `# Comandos diretos no terminal (sem carregar ferramentas extras):
equinox context --scope meu-projeto
equinox map .                    # mapa do repositório
equinox symbol compute_ --repo . # pula direto para arquivo:linha
equinox wiki . --gpu             # compila notas do projeto na GPU ($0)
equinox review . --engine local  # revisão rápida em 3 pontos
equinox filter -- git status`,
    `# Direct terminal commands (no extra tool schemas loaded):
equinox context --scope my-project
equinox map .                    # repository map
equinox symbol compute_ --repo . # jump straight to file:line
equinox wiki . --gpu             # compile project notes on local GPU ($0)
equinox review . --engine local  # quick 3-bullet review
equinox filter -- git status`
  );

  return (
    <Overlay
      open={true}
      onClose={onClose}
      variant="modal-wide"
      ariaLabel={t('Ajustes do Equinox', 'Equinox Settings')}
    >
      <div className="st-drawer-head">
        <h3 className="st-drawer-title">{t('Ajustes do Equinox', 'Equinox Settings')}</h3>
        <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={onClose}>
          <X size={14} />
        </button>
      </div>

      <div className="st-prefs-grid">
        <aside className="st-prefs-rail">
          {(
            [
              ['connections', t('Suas IAs e economia', 'Your AIs & saving'), Plug],
              ['local', t('GPU local', 'Local GPU'), Cpu],
              ['memory', t('Memória', 'Memory'), Brain],
              ['rules', t('Regras', 'Rules'), BookOpen],
              ['remote', t('Celular', 'Phone'), Smartphone],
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
          {/* TAB 1: YOUR AIs & SAVING */}
          {tab === 'connections' && (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 16 }}>
              <div className="st-panel">
                {(
                  [
                    ['claude', 'Claude Code', setup?.claude_connected],
                    ['codex', 'Codex', setup?.codex_connected],
                    ['gemini', 'Antigravity', setup?.gemini_connected],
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
                      {connected ? (
                        <>
                          <Check size={12} /> {t('Conectado', 'Connected')}
                        </>
                      ) : (
                        t('Conectar', 'Connect')
                      )}
                    </button>
                  </div>
                ))}
              </div>

              <div className="st-panel">
                <div className="st-row">
                  <div>
                    <div className="st-row-title">
                      {t('Usar sua GPU em tarefas simples automaticamente', 'Route small tasks to your GPU automatically')}
                    </div>
                    <div className="st-row-sub">
                      {t(
                        'Envia testes pequenos e filtros de terminal para o seu computador sem gastar cota.',
                        'Sends small tests and terminal filtering to your computer so paid quota lasts longer.'
                      )}
                    </div>
                  </div>
                  <button
                    className={`eq-switch ${setup?.enforce_hooks ? 'on' : ''}`}
                    aria-label={t('Roteamento automático', 'Automatic routing')}
                    onClick={async () => {
                      const r = await api.setupHooks(!(setup?.enforce_hooks ?? true));
                      onToast(r.message);
                      onRefresh();
                    }}
                  />
                </div>

                <div className="st-row">
                  <div>
                    <div className="st-row-title">{t('Quanto priorizar sua GPU local', 'How much to use your local GPU')}</div>
                    <div className="st-row-sub">
                      {t(
                        'Equilibrado envia só tarefas pequenas; Máximo tenta aproveitar sua GPU com mais frequência.',
                        'Balanced sends only small edits; Maximum tries your local GPU more often.'
                      )}
                    </div>
                  </div>
                  <div className="eq-seg">
                    {(['balanced', 'maximum'] as const).map((m) => (
                      <button
                        key={m}
                        className={`eq-seg-btn ${setup?.offload_mode === m ? 'active' : ''}`}
                        onClick={async () => {
                          await api.setupOffloadMode(m);
                          onToast(
                            m === 'balanced'
                              ? t('Modo Equilibrado ativado.', 'Balanced GPU mode enabled.')
                              : t('Modo Máximo ativado.', 'Maximum GPU mode enabled.')
                          );
                          onRefresh();
                        }}
                      >
                        {m === 'balanced' ? t('Equilibrado', 'Balanced') : t('Máximo', 'Maximum')}
                      </button>
                    ))}
                  </div>
                </div>

                <div className="st-row">
                  <div>
                    <div className="st-row-title">{t('Respostas mais curtas', 'Shorter replies')}</div>
                    <div className="st-row-sub">
                      {t(
                        'Pede respostas mais objetivas em CLAUDE.md, AGENTS.md e GEMINI.md para reduzir gasto de saída.',
                        'Asks for concise replies in CLAUDE.md, AGENTS.md, and GEMINI.md to cut output token spend.'
                      )}
                    </div>
                  </div>
                  <div className="eq-seg">
                    {(
                      [
                        ['off', t('Normal', 'Normal')],
                        ['direct', t('Direto', 'Direct')],
                        ['ultra', t('Ultra', 'Ultra')],
                      ] as const
                    ).map(([m, lbl]) => (
                      <button
                        key={m}
                        className={`eq-seg-btn ${(setup?.terse_mode ?? 'direct') === m ? 'active' : ''}`}
                        onClick={() => handleTerseMode(m)}
                      >
                        {lbl}
                      </button>
                    ))}
                  </div>
                </div>

                <div className="st-row">
                  <div>
                    <div className="st-row-title">{t('Iniciar junto com o computador', 'Start when you sign in')}</div>
                    <div className="st-row-sub">
                      {t(
                        'Mantém o Equinox silencioso em segundo plano.',
                        'Keeps Equinox running quietly in the background.'
                      )}
                    </div>
                  </div>
                  <button
                    className={`eq-switch ${setup?.autostart_enabled ? 'on' : ''}`}
                    aria-label={t('Iniciar com o sistema', 'Start at login')}
                    onClick={async () => {
                      const next = !(setup?.autostart_enabled ?? false);
                      await api.setupAutostart(next);
                      onToast(
                        next
                          ? t('Início automático ativado.', 'Start at login enabled.')
                          : t('Início automático desativado.', 'Start at login disabled.')
                      );
                      onRefresh();
                    }}
                  />
                </div>
              </div>

              <details className="eq-more">
                <summary>{t('Comandos de terminal (opcional)', 'Command-line cheat sheet (optional)')}</summary>
                <div className="eq-more-body" style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                  <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
                    <button
                      className="eq-btn ghost sm"
                      onClick={async () => {
                        try {
                          if (!navigator.clipboard?.writeText) throw new Error('blocked');
                          await navigator.clipboard.writeText(cliCheatsheet);
                          onToast(t('Comandos copiados.', 'Commands copied.'));
                        } catch {
                          onToast(t('Não foi possível copiar automaticamente.', 'Could not copy automatically.'));
                        }
                      }}
                    >
                      <Copy size={12} /> {t('Copiar', 'Copy')}
                    </button>
                  </div>
                  <pre className="eq-code-box" style={{ margin: 0 }}>{cliCheatsheet}</pre>
                </div>
              </details>
            </div>
          )}

          {/* TAB 2: LOCAL GPU */}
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
              <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                <input
                  className="eq-input"
                  style={{ flex: 1, minWidth: 160 }}
                  placeholder={t('Buscar na memória compartilhada…', 'Search shared memory…')}
                  value={memQuery}
                  onChange={(e) => setMemQuery(e.target.value)}
                />
                <button
                  className="eq-btn soft sm"
                  onClick={async () => {
                    const r = await api.wikiAutoMem();
                    onToast(
                      t(
                        `${tn(r.sessions_ingested, ['sessão lida', 'sessões lidas'], ['session read', 'sessions read'])}, ${tn(r.memories_created, ['nota salva', 'notas salvas'], ['note saved', 'notes saved'])}.`,
                        `Read ${tn(r.sessions_ingested, ['sessão', 'sessões'], ['session', 'sessions'])}, saved ${tn(r.memories_created, ['nota', 'notas'], ['note', 'notes'])}.`
                      )
                    );
                    api.brainList().then((b) => setMemories(b.items)).catch(() => {});
                  }}
                >
                  <Sparkles size={12} /> {t('Capturar sessões', 'Capture sessions')}
                </button>
                <button
                  className="eq-btn soft sm"
                  onClick={async () => {
                    const r = await api.brainConsolidate();
                    onToast(
                      t(
                        `${tn(r.created.length, ['resumo consolidado', 'resumos consolidados'], ['summary consolidated', 'summaries consolidated'])} na GPU.`,
                        `Consolidated ${tn(r.created.length, ['resumo', 'resumos'], ['summary', 'summaries'])} on local GPU.`
                      )
                    );
                    api.brainList().then((b) => setMemories(b.items)).catch(() => {});
                  }}
                >
                  {t('Consolidar', 'Consolidate')}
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
                  onToast(t('Nota salva na memória de todas as IAs.', 'Saved to shared memory for all AIs.'));
                  api.brainList().then((b) => setMemories(b.items)).catch(() => {});
                }}
                style={{ display: 'flex', gap: 8 }}
              >
                <input
                  className="eq-input"
                  placeholder={t('Título rápido', 'Short title')}
                  value={newMemTitle}
                  onChange={(e) => setNewMemTitle(e.target.value)}
                  required
                />
                <input
                  className="eq-input"
                  placeholder={t('Preferência ou decisão', 'Preference or decision')}
                  value={newMemBody}
                  onChange={(e) => setNewMemBody(e.target.value)}
                  required
                />
                <button className="eq-btn primary sm" type="submit">
                  {t('Salvar', 'Save')}
                </button>
              </form>

              <div className="st-panel">
                {memories.slice(0, 12).map((m) => (
                  <div key={m.id} className="st-row">
                    <div style={{ minWidth: 0 }}>
                      <div className="st-row-title">{m.title}</div>
                      <div className="st-row-sub">
                        {m.scope} · {m.content.slice(0, 110)}
                      </div>
                    </div>
                    <button
                      className="st-icon-btn"
                      aria-label={t('Remover nota', 'Delete note')}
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
              <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 12 }}>
                <span style={{ fontSize: 13, color: 'var(--eq-ink-2)' }}>
                  {t(
                    'Escreva uma vez e sincronize para Claude, Codex e Antigravity.',
                    'Write once and sync to Claude, Codex, and Antigravity.'
                  )}
                </span>
                <button
                  className="eq-btn soft sm"
                  onClick={async () => {
                    const r = await api.rulesSync();
                    onToast(
                      t(
                        r.message || 'Regras sincronizadas.',
                        `Synced ${r.active_rules_count} active ${r.active_rules_count === 1 ? 'rule' : 'rules'} to ${r.synced_files.length} ${r.synced_files.length === 1 ? 'file' : 'files'}.`
                      )
                    );
                  }}
                >
                  {t('Sincronizar agora', 'Sync now')}
                </button>
              </div>

              <form
                onSubmit={async (e) => {
                  e.preventDefault();
                  if (!newRuleTitle.trim() || !newRuleContent.trim()) return;
                  await api.ruleCreate({
                    title: newRuleTitle.trim(),
                    content: newRuleContent.trim(),
                    scope: 'global',
                  });
                  setNewRuleTitle('');
                  setNewRuleContent('');
                  onToast(t('Regra adicionada.', 'Rule added.'));
                  api.rulesList().then((r) => setRules(r.rules)).catch(() => {});
                }}
                style={{ display: 'flex', gap: 8 }}
              >
                <input
                  className="eq-input"
                  placeholder={t('Nome da regra', 'Rule name')}
                  value={newRuleTitle}
                  onChange={(e) => setNewRuleTitle(e.target.value)}
                  required
                />
                <input
                  className="eq-input"
                  placeholder={t('Instrução curta', 'Short instruction')}
                  value={newRuleContent}
                  onChange={(e) => setNewRuleContent(e.target.value)}
                  required
                />
                <button className="eq-btn primary sm" type="submit">
                  {t('Adicionar', 'Add')}
                </button>
              </form>

              <div className="st-panel">
                {rules.map((r) => (
                  <div key={r.id} className="st-row">
                    <div className="st-row-left">
                      <button
                        className={`eq-switch ${r.enabled ? 'on' : ''}`}
                        aria-label={r.title}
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
                      aria-label={t('Remover regra', 'Delete rule')}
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

          {/* TAB 5: PHONE ACCESS (SAFE <img> QR, PAUSED STATE HIDES QR & PIN) */}
          {tab === 'remote' && (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 16 }}>
              <div className="st-panel">
                <div className="st-row">
                  <div>
                    <div className="st-row-title">{t('Acesso pelo celular', 'Phone access')}</div>
                    <div className="st-row-sub">
                      {t(
                        'Pareie seu iPhone ou Android por QR Code na mesma rede Wi-Fi ou Tailscale.',
                        'Pair your phone by QR code on the same Wi-Fi or Tailscale network.'
                      )}
                    </div>
                  </div>
                  <button
                    className={`eq-switch ${remote?.enabled ? 'on' : ''}`}
                    aria-label={t('Ativar acesso pelo celular', 'Toggle phone access')}
                    onClick={async () => {
                      const next = await api.remoteConfig({ enabled: !(remote?.enabled ?? false) });
                      setRemote(next);
                      onToast(
                        next.enabled
                          ? t('Acesso pelo celular ativado.', 'Phone access turned on.')
                          : t('Acesso pelo celular desligado.', 'Phone access turned off.')
                      );
                    }}
                  />
                </div>
                <div className="st-row">
                  <div>
                    <div className="st-row-title">{t('Alertas no sistema', 'Desktop notifications')}</div>
                    <div className="st-row-sub">
                      {t(
                        'Notificação discreta quando uma IA ficar esperando sua resposta.',
                        'Quiet desktop alert when an AI is waiting on your answer.'
                      )}
                    </div>
                  </div>
                  <button
                    className={`eq-switch ${remote?.ombro_notifications ? 'on' : ''}`}
                    aria-label={t('Alertas no sistema', 'Toggle desktop alerts')}
                    onClick={async () => {
                      const next = await api.remoteConfig({
                        ombro_notifications: !(remote?.ombro_notifications ?? true),
                      });
                      setRemote(next);
                    }}
                  />
                </div>
              </div>

              {remote?.enabled ? (
                <div
                  className="st-panel-pad"
                  style={{
                    display: 'grid',
                    gridTemplateColumns: '164px 1fr',
                    gap: 20,
                    alignItems: 'center',
                  }}
                >
                  <div className="st-qr-box">
                    {qrImgSrc ? (
                      <img src={qrImgSrc} alt={t('QR Code de pareamento', 'Pairing QR code')} />
                    ) : (
                      <span style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>QR</span>
                    )}
                  </div>
                  <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                    <div>
                      <div className="st-section-label">{t('PIN de pareamento', 'Pairing PIN')}</div>
                      <div className="mono" style={{ fontSize: 28, fontWeight: 700, letterSpacing: '0.16em', marginTop: 2 }}>
                        {remote.pin ?? '—'}
                      </div>
                    </div>
                    <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)' }}>
                      <div>
                        URL: <span className="mono">{remote.preferred_url}</span>
                      </div>
                      {remote.tailscale_ip && (
                        <div style={{ color: 'var(--eq-green)', marginTop: 2 }}>
                          {t(`Tailscale detectado (${remote.tailscale_ip})`, `Tailscale detected (${remote.tailscale_ip})`)}
                        </div>
                      )}
                    </div>
                    <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                      <button
                        className="eq-btn soft sm"
                        disabled={!remote.pair_url}
                        onClick={async () => {
                          try {
                            if (!remote.pair_url || !navigator.clipboard?.writeText) throw new Error('blocked');
                            await navigator.clipboard.writeText(remote.pair_url);
                            onToast(t('Link de pareamento copiado.', 'Pairing link copied.'));
                          } catch {
                            onToast(t('Não foi possível copiar automaticamente.', 'Could not copy automatically.'));
                          }
                        }}
                      >
                        <Copy size={12} /> {t('Copiar link', 'Copy link')}
                      </button>
                      <button
                        className="eq-btn soft sm"
                        onClick={async () => {
                          const next = await api.remoteRotate();
                          setRemote(next);
                          onToast(t('Novo PIN gerado.', 'New PIN generated.'));
                        }}
                      >
                        <RefreshCw size={12} /> {t('Novo PIN', 'New PIN')}
                      </button>
                    </div>
                  </div>
                </div>
              ) : (
                <div className="st-panel-pad" style={{ fontSize: 13, color: 'var(--eq-ink-2)' }}>
                  {t(
                    'Acesso pelo celular está desligado. Ative a chave acima para gerar o QR Code e o PIN.',
                    'Phone access is off. Turn on the switch above to show the QR code and PIN.'
                  )}
                </div>
              )}
            </div>
          )}
        </div>
      </div>
    </Overlay>
  );
}
