import { useEffect, useState } from 'react';
import {
  ChevronDown,
  ChevronRight,
  Cpu,
  Download,
  ExternalLink,
  FlaskConical,
  Gem,
  Heart,
  KeyRound,
  RefreshCw,
  Search,
  Sparkles,
  Trash2,
  Trophy,
} from 'lucide-react';
import {
  api,
  AutoResearchResult,
  CatalogResponse,
  HfDiscoveredGem,
  ModelRecommendation,
  SetupStatus,
} from '../api';
import { fetchCached, getCached, invalidateCachedPrefix } from '../cache';
import { ArenaPanel } from './ArenaPanel';

type UseCaseTab = 'coding' | 'gems' | 'reasoning' | 'fast' | 'balanced' | 'hf_radar';

interface Props {
  setup: SetupStatus | null;
  onRefresh: () => void;
  onToast: (msg: string) => void;
}

function fitTone(fit: string): 'green' | 'blue' | 'amber' | 'gray' {
  if (fit === 'ideal') return 'green';
  if (fit === 'good') return 'blue';
  if (fit === 'tight') return 'amber';
  return 'gray';
}

function fmtCompact(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
  return String(n);
}

function AxisBar({ label, value }: { label: string; value: number }) {
  const color = value >= 85 ? '#15803d' : value >= 70 ? '#0066ff' : '#71717a';
  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 3, minWidth: 68 }}>
      <div
        style={{
          display: 'flex',
          justifyContent: 'space-between',
          fontSize: 10.5,
          color: 'var(--eq-ink-3)',
          fontVariantNumeric: 'tabular-nums',
        }}
      >
        <span>{label}</span>
        <strong style={{ color: 'var(--eq-ink-2)', fontWeight: 600 }}>{value}</strong>
      </div>
      <div style={{ height: 3, borderRadius: 99, background: 'rgba(0,0,0,0.07)', overflow: 'hidden' }}>
        <div
          style={{
            width: `${Math.max(6, Math.min(100, value))}%`,
            height: '100%',
            borderRadius: 99,
            background: color,
          }}
        />
      </div>
    </div>
  );
}

export function LocalModelExplorer({ setup, onRefresh, onToast }: Props) {
  const [section, setSection] = useState<'catalog' | 'arena'>('catalog');
  const [useCase, setUseCase] = useState<UseCaseTab>('coding');
  const [onlyFitsGpu, setOnlyFitsGpu] = useState(true);
  const [catalog, setCatalog] = useState<CatalogResponse | null>(() => getCached('models:coding'));
  const [loading, setLoading] = useState(() => !getCached('models:coding'));
  const [refreshingIntel, setRefreshingIntel] = useState(false);
  const [expandedId, setExpandedId] = useState<string | null>(null);

  const [autoRun, setAutoRun] = useState<AutoResearchResult | null>(
    () => getCached<{ latest_autoresearch: AutoResearchResult | null }>('kaizen')?.latest_autoresearch ?? null
  );
  const [busy, setBusy] = useState<string | null>(null);

  // Optional Artificial Analysis / LLM Insights API key popover (hidden at rest!)
  const [aaOpen, setAaOpen] = useState(false);
  const [aaKeyInput, setAaKeyInput] = useState('');

  // Live Hugging Face Radar search state
  const [hfQuery, setHfQuery] = useState('');
  const [hfSearchResults, setHfSearchResults] = useState<HfDiscoveredGem[] | null>(null);
  const [searchingHf, setSearchingHf] = useState(false);

  async function loadCatalog(uc: UseCaseTab, forceRefresh = false) {
    const apiUc = uc === 'hf_radar' ? 'coding' : uc;
    const key = `models:${apiUc}`;
    const cached = getCached<CatalogResponse>(key);
    if (cached && !forceRefresh) {
      setCatalog(cached);
      setLoading(false);
    }
    if (forceRefresh) setRefreshingIntel(true);
    else if (!cached && !catalog) setLoading(true);
    try {
      const res = await fetchCached(
        key,
        () => api.modelsRecommend(apiUc, forceRefresh),
        { maxAgeMs: 90_000, force: forceRefresh }
      );
      setCatalog(res);
      if (forceRefresh) {
        onToast(`Scores sincronizados: ${res.active_sources.join(' · ')}`);
      }
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao carregar catálogo local.');
    } finally {
      setLoading(false);
      setRefreshingIntel(false);
    }
  }

  useEffect(() => {
    loadCatalog(useCase, false);
  }, [useCase]);

  useEffect(() => {
    fetchCached('kaizen', () => api.kaizenDashboard(), { maxAgeMs: 45_000 })
      .then((k) => setAutoRun(k.latest_autoresearch))
      .catch(() => {});
  }, []);

  async function handleInstall(id: string, displayName: string) {
    setBusy(`inst_${id}`);
    try {
      const res = await api.setupInstallModel(id);
      invalidateCachedPrefix('models:');
      invalidateCachedPrefix('setup:');
      invalidateCachedPrefix('arena');
      onToast(res.message || `Instalando/ativando ${displayName}…`);
      onRefresh();
      await loadCatalog(useCase, true);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao instalar modelo.');
    } finally {
      setBusy(null);
    }
  }

  async function handleUninstall(id: string) {
    setBusy(`del_${id}`);
    try {
      const r = await api.setupUninstallModel(id);
      invalidateCachedPrefix('models:');
      invalidateCachedPrefix('setup:');
      invalidateCachedPrefix('arena');
      onToast(r.message);
      onRefresh();
      await loadCatalog(useCase, true);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao remover modelo.');
    } finally {
      setBusy(null);
    }
  }

  async function handleAutoresearch() {
    setBusy('autoresearch');
    try {
      const r = await api.autoresearchRun();
      setAutoRun(r);
      onToast(`Vencedor na sua GPU: ${r.winner_model || 'concluído'}.`);
      await loadCatalog(useCase, false);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro no torneio local.');
    } finally {
      setBusy(null);
    }
  }

  async function handleSaveAaKey(e: React.FormEvent) {
    e.preventDefault();
    setBusy('aa_key');
    try {
      const r = await api.modelsIntelConfig(aaKeyInput.trim());
      onToast(r.message);
      setAaKeyInput('');
      setAaOpen(false);
      await loadCatalog(useCase, true);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao salvar chave API.');
    } finally {
      setBusy(null);
    }
  }

  async function handleHfSearch(e: React.FormEvent) {
    e.preventDefault();
    const q = hfQuery.trim();
    if (!q) {
      setHfSearchResults(null);
      return;
    }
    setSearchingHf(true);
    try {
      const r = await api.modelsHfSearch(q);
      setHfSearchResults(r.gems);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao buscar no Hugging Face.');
    } finally {
      setSearchingHf(false);
    }
  }

  const allModels = catalog?.models ?? [];
  const filteredModels: ModelRecommendation[] = allModels.filter((m) => {
    if (onlyFitsGpu && m.fit === 'too_heavy' && !m.already_installed && !m.active) {
      return false;
    }
    if (useCase === 'gems') {
      return m.tier === 'hidden_gem';
    }
    return true;
  });

  const hiddenCount = allModels.length - filteredModels.length;
  const gemsToDisplay = hfSearchResults ?? catalog?.hf_gems ?? [];
  const job = setup?.install_job;

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
      {/* Top 2-Mode Switcher: Catálogo & Radar <-> Arena (Meu Benchmark Customizado) */}
      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 10, flexWrap: 'wrap' }}>
        <div className="eq-seg">
          <button
            className={`eq-seg-btn ${section === 'catalog' ? 'active' : ''}`}
            onClick={() => setSection('catalog')}
          >
            <Cpu size={12} style={{ marginRight: 5, verticalAlign: '-1px' }} />
            Catálogo & Radar
          </button>
          <button
            className={`eq-seg-btn ${section === 'arena' ? 'active' : ''}`}
            onClick={() => setSection('arena')}
          >
            <FlaskConical size={12} style={{ marginRight: 5, verticalAlign: '-1px' }} />
            Arena (Meu Benchmark)
          </button>
        </div>
        {section === 'catalog' && (
          <button className="eq-btn ghost sm" onClick={() => setSection('arena')}>
            Testar modelos na minha GPU →
          </button>
        )}
      </div>

      {section === 'arena' ? (
        <ArenaPanel onRefresh={onRefresh} onToast={onToast} />
      ) : (
      <>
      {/* 1. Hardware Physics & Smart Personalized Advisor */}
      <div className="st-panel">
        <div className="st-row">
          <div style={{ minWidth: 0 }}>
            <div className="st-row-title" style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
              <Cpu size={14} />
              <span>Ativo: {setup?.active_local_model || 'Nenhum'}</span>
              {catalog && (
                <span className="eq-pill green">
                  {catalog.usable_vram_gb > 0
                    ? `${catalog.usable_vram_gb.toFixed(1)} GB VRAM úteis`
                    : `${catalog.ram_gb.toFixed(0)} GB RAM`}
                </span>
              )}
            </div>
            <div className="st-row-sub">{catalog?.hardware_tier_label || 'Detectando placa de vídeo e RAM…'}</div>
          </div>

          <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap', justifyContent: 'flex-end' }}>
            <button
              className="eq-btn soft sm"
              title="Testar latência da GPU local agora"
              onClick={async () => {
                const r = await api.setupTestLocal();
                onToast(r.ok ? `GPU respondeu em ${r.latency_ms}ms (${r.model}).` : r.reply);
              }}
            >
              Testar
            </button>
            <button
              className="eq-btn soft sm"
              disabled={refreshingIntel}
              title="Atualizar scores ao vivo do Hugging Face, Aider Polyglot, EvalPlus e Artificial Analysis"
              onClick={() => loadCatalog(useCase, true)}
            >
              <RefreshCw size={12} className={refreshingIntel ? 'spin' : ''} />
              {refreshingIntel ? 'Sincronizando…' : 'Scores'}
            </button>
            <button
              className={`eq-btn sm ${catalog?.aa_key_configured ? 'soft' : 'ghost'}`}
              title="Conectar API gratuita da Artificial Analysis / LLM Insights"
              onClick={() => setAaOpen((v) => !v)}
            >
              <KeyRound size={12} /> {catalog?.aa_key_configured ? 'AA Ativo' : 'API AA'}
            </button>
            <button
              className="eq-btn primary sm"
              disabled={busy === 'autoresearch'}
              onClick={handleAutoresearch}
            >
              <Trophy size={12} /> {busy === 'autoresearch' ? 'Testando…' : 'Torneio'}
            </button>
          </div>
        </div>

        {/* Optional Artificial Analysis / LLM Insights Free Key Drawer (tucked away at rest!) */}
        {aaOpen && (
          <form
            onSubmit={handleSaveAaKey}
            className="st-row"
            style={{ background: 'var(--eq-canvas)', gap: 8, flexWrap: 'wrap' }}
          >
            <div style={{ flex: 1, minWidth: 220 }}>
              <div style={{ fontSize: 12, fontWeight: 600, marginBottom: 4 }}>
                Artificial Analysis / LLM Insights API (gratuita em artificialanalysis.ai)
              </div>
              <input
                type="password"
                className="eq-input"
                placeholder="Cole sua x-api-key (ou deixe vazio para remover)…"
                value={aaKeyInput}
                onChange={(e) => setAaKeyInput(e.target.value)}
              />
            </div>
            <div style={{ display: 'flex', gap: 6, alignSelf: 'flex-end' }}>
              <button type="button" className="eq-btn soft sm" onClick={() => setAaOpen(false)}>
                Fechar
              </button>
              <button type="submit" className="eq-btn primary sm" disabled={busy === 'aa_key'}>
                Salvar & sincronizar
              </button>
            </div>
          </form>
        )}

        {/* Personalized Hardware Insight */}
        {catalog && (
          <div style={{ padding: '12px 16px', borderTop: '1px solid var(--eq-line)', background: 'rgba(0, 102, 255, 0.025)' }}>
            <div style={{ fontSize: 12.5, fontWeight: 600, color: 'var(--eq-ink)', display: 'flex', alignItems: 'center', gap: 6 }}>
              <Sparkles size={13} color="#0066ff" />
              {catalog.advisor_headline_pt}
            </div>
            <div style={{ fontSize: 12, color: 'var(--eq-ink-2)', marginTop: 3, lineHeight: 1.45 }}>
              {catalog.advisor_detail_pt}
            </div>
            <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap', marginTop: 8 }}>
              <span style={{ fontSize: 10.5, color: 'var(--eq-ink-3)' }}>Fontes ativas:</span>
              {catalog.active_sources.map((src) => (
                <span key={src} className="eq-pill gray" style={{ fontSize: 10.5, padding: '1px 7px' }}>
                  {src}
                </span>
              ))}
            </div>
          </div>
        )}

        {/* Live Download Progress */}
        {job && job.state === 'running' && (
          <div style={{ padding: '10px 16px', borderTop: '1px solid var(--eq-line)', background: 'var(--eq-canvas)' }}>
            <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 12, fontWeight: 600, marginBottom: 5 }}>
              <span>{job.step}</span>
              <span className="mono">{job.percent}%</span>
            </div>
            <div className="st-track" style={{ marginBottom: 4 }}>
              <div className="st-track-fill" style={{ width: `${Math.max(4, job.percent)}%`, background: '#0066ff' }} />
            </div>
            <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>{job.message}</div>
          </div>
        )}

        {/* AutoResearch Local Tournament Winner */}
        {autoRun && autoRun.winner_model && (
          <div className="st-row" style={{ background: 'var(--eq-green-bg)' }}>
            <div>
              <div className="st-row-title">Vencedor no torneio real da sua GPU: {autoRun.winner_model}</div>
              <div className="st-row-sub">{autoRun.summary_pt}</div>
            </div>
            <button
              className="eq-btn primary sm"
              onClick={() => handleInstall(autoRun.winner_model, autoRun.winner_model)}
            >
              Ativar
            </button>
          </div>
        )}
      </div>

      {/* 2. Calm Intent Filter Bar + VRAM Filter */}
      <div
        style={{
          display: 'flex',
          alignItems: 'center',
          justifyContent: 'space-between',
          gap: 10,
          flexWrap: 'wrap',
        }}
      >
        <div className="eq-seg" style={{ flexWrap: 'wrap' }}>
          {(
            [
              ['coding', 'Código'],
              ['gems', 'Joias escondidas'],
              ['reasoning', 'Raciocínio'],
              ['fast', 'Leve (0 spill)'],
              ['balanced', 'Geral'],
              ['hf_radar', 'Radar HF'],
            ] as const
          ).map(([id, label]) => (
            <button
              key={id}
              className={`eq-seg-btn ${useCase === id ? 'active' : ''}`}
              onClick={() => setUseCase(id)}
            >
              {id === 'gems' && <Gem size={11} style={{ marginRight: 4, verticalAlign: '-1px' }} />}
              {label}
            </button>
          ))}
        </div>

        {useCase !== 'hf_radar' && (
          <button
            className={`eq-btn sm ${onlyFitsGpu ? 'soft' : 'ghost'}`}
            onClick={() => setOnlyFitsGpu((v) => !v)}
            title="Oculta modelos que excedem sua VRAM para manter o catálogo limpo"
          >
            {onlyFitsGpu
              ? `Só o que cabe${hiddenCount > 0 ? ` (+${hiddenCount} maiores)` : ''}`
              : 'Mostrando todos'}
          </button>
        )}
      </div>

      {/* 3A. CURATED + LIVE-ENRICHED MODEL LIST */}
      {useCase !== 'hf_radar' ? (
        loading && !catalog ? (
          <div className="eq-empty">Analisando VRAM real e sincronizando scores…</div>
        ) : (
          <div className="st-panel">
            {filteredModels.map((m) => {
              const isOpen = expandedId === m.id;
              const usable = Math.max(1, catalog?.usable_vram_gb || 16);
              const weightsPct = Math.min(100, (m.size_gb / usable) * 100);
              const kvPct = Math.min(100 - weightsPct, (m.kv_cache_gb / usable) * 100);

              return (
                <div key={m.id} style={{ borderBottom: '1px solid var(--eq-line)' }}>
                  {/* Scannable Row (2-second clarity) */}
                  <div
                    className="st-row clickable"
                    style={{ borderBottom: 'none', alignItems: 'flex-start', paddingTop: 13, paddingBottom: 13 }}
                    onClick={() => setExpandedId(isOpen ? null : m.id)}
                  >
                    <div style={{ display: 'flex', gap: 10, flex: 1, minWidth: 0 }}>
                      <div style={{ paddingTop: 3, color: 'var(--eq-ink-4)' }}>
                        {isOpen ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
                      </div>

                      <div style={{ flex: 1, minWidth: 0 }}>
                        {/* Title + Semantic Badges */}
                        <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                          <span className="st-row-title">{m.name}</span>
                          {m.active && <span className="eq-pill green">Ativo</span>}
                          {m.recommended && !m.active && <span className="eq-pill blue">Melhor escolha</span>}
                          {m.tier === 'hidden_gem' && (
                            <span
                              className="eq-pill"
                              style={{
                                background: 'rgba(109, 40, 217, 0.08)',
                                color: '#6d28d9',
                              }}
                            >
                              Joia escondida
                            </span>
                          )}
                          {m.architecture.includes('Mamba') && (
                            <span className="eq-pill gray">Mamba-2</span>
                          )}
                          {m.local_perf && (
                            <span className="eq-pill green">
                              Na sua GPU: {Math.round(m.local_perf.avg_quality)}/100 ({m.local_perf.tasks_run})
                            </span>
                          )}
                        </div>

                        {/* Concise tagline + honest specs */}
                        <div className="st-row-sub" style={{ marginTop: 2 }}>
                          {m.tagline}
                        </div>
                        <div
                          style={{
                            display: 'flex',
                            alignItems: 'center',
                            gap: 8,
                            flexWrap: 'wrap',
                            marginTop: 5,
                            fontSize: 11.5,
                            color: 'var(--eq-ink-3)',
                            fontVariantNumeric: 'tabular-nums',
                          }}
                        >
                          <span className={`eq-pill ${fitTone(m.fit)}`} style={{ fontSize: 10.5, padding: '1px 7px' }}>
                            {m.fit_label}
                          </span>
                          <span>{m.size_gb.toFixed(1)} GB</span>
                          <span>· {m.context_k}K ctx</span>
                          <span>· {m.speed_hint}</span>
                          <span>· {m.license}</span>
                          {m.live_intel?.hf_likes != null && (
                            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 3 }}>
                              · <Heart size={10} /> {fmtCompact(m.live_intel.hf_likes)}
                            </span>
                          )}
                        </div>

                        {/* Coherent 4-Axis Capability Strip (same 0-100 scale across all models!) */}
                        <div
                          style={{
                            display: 'grid',
                            gridTemplateColumns: 'repeat(4, minmax(68px, 118px))',
                            gap: 12,
                            marginTop: 9,
                          }}
                        >
                          <AxisBar label="Código" value={m.scores.code} />
                          <AxisBar label="Agentes" value={m.scores.agents} />
                          <AxisBar label="Raciocínio" value={m.scores.reasoning} />
                          <AxisBar label="Eficiência" value={m.scores.efficiency} />
                        </div>
                      </div>
                    </div>

                    {/* Right Action Column */}
                    <div
                      style={{ display: 'flex', alignItems: 'center', gap: 6, flexShrink: 0 }}
                      onClick={(e) => e.stopPropagation()}
                    >
                      {!m.active && (
                        <button
                          className={`eq-btn sm ${m.recommended ? 'primary' : 'soft'}`}
                          disabled={busy === `inst_${m.id}` || job?.state === 'running'}
                          onClick={() => handleInstall(m.id, m.name)}
                        >
                          <Download size={12} /> {m.already_installed ? 'Usar' : 'Baixar'}
                        </button>
                      )}
                      {m.already_installed && (
                        <button
                          className="st-icon-btn"
                          title="Remover modelo do disco"
                          disabled={busy === `del_${m.id}`}
                          onClick={() => handleUninstall(m.id)}
                        >
                          <Trash2 size={13} />
                        </button>
                      )}
                    </div>
                  </div>

                  {/* Expanded Progressive Disclosure Panel */}
                  {isOpen && (
                    <div
                      style={{
                        padding: '12px 18px 16px 38px',
                        background: 'var(--eq-canvas)',
                        borderTop: '1px solid var(--eq-line)',
                        display: 'flex',
                        flexDirection: 'column',
                        gap: 12,
                      }}
                    >
                      {/* Honest Rationale + Caveat */}
                      <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 12 }}>
                        <div>
                          <div style={{ fontSize: 11, fontWeight: 600, color: 'var(--eq-ink-3)', textTransform: 'uppercase', letterSpacing: '0.03em' }}>
                            Por que escolher
                          </div>
                          <div style={{ fontSize: 12.5, color: 'var(--eq-ink)', marginTop: 3, lineHeight: 1.45 }}>
                            {m.reason}
                          </div>
                          <div style={{ fontSize: 12, color: 'var(--eq-ink-2)', marginTop: 4 }}>
                            {m.why_for_you_pt}
                          </div>
                        </div>
                        <div>
                          <div style={{ fontSize: 11, fontWeight: 600, color: 'var(--eq-ink-3)', textTransform: 'uppercase', letterSpacing: '0.03em' }}>
                            Trade-off honesto
                          </div>
                          <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', marginTop: 3, lineHeight: 1.45 }}>
                            {m.tradeoff}
                          </div>

                          {/* Visual VRAM Budget Bar */}
                          <div style={{ marginTop: 10 }}>
                            <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 11, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                              <span>Memória estimada (pesos + contexto)</span>
                              <span className="mono">{m.total_vram_needed_gb.toFixed(1)} GB</span>
                            </div>
                            <div style={{ display: 'flex', height: 6, borderRadius: 99, background: 'rgba(0,0,0,0.08)', overflow: 'hidden', gap: 1 }}>
                              <div style={{ width: `${weightsPct}%`, background: m.ram_spill_gb > 0 ? '#b45309' : '#111111' }} />
                              {kvPct > 0 && <div style={{ width: `${kvPct}%`, background: '#0066ff' }} />}
                            </div>
                            <div style={{ fontSize: 11, color: 'var(--eq-ink-3)', marginTop: 3 }}>
                              {m.fit_detail_pt}
                            </div>
                          </div>
                        </div>
                      </div>

                      {/* Benchmarks + Real Local Telemetry */}
                      <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fit, minmax(170px, 1fr))', gap: 8 }}>
                        {m.benchmarks.map((b) => (
                          <div
                            key={`${b.label}-${b.benchmark}`}
                            style={{
                              background: '#ffffff',
                              border: '1px solid var(--eq-line)',
                              borderRadius: 8,
                              padding: '8px 10px',
                            }}
                          >
                            <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 11.5 }}>
                              <span style={{ fontWeight: 600 }}>{b.label}</span>
                              <strong className="mono">{b.display}</strong>
                            </div>
                            <div style={{ fontSize: 10.5, color: 'var(--eq-ink-3)', marginTop: 2 }}>
                              {b.benchmark} {b.source ? `· ${b.source}` : ''}
                            </div>
                            <div style={{ height: 3, borderRadius: 99, background: 'rgba(0,0,0,0.06)', marginTop: 5 }}>
                              <div
                                style={{
                                  width: `${Math.max(4, Math.min(100, b.score))}%`,
                                  height: '100%',
                                  borderRadius: 99,
                                  background: b.score >= 75 ? '#15803d' : '#0066ff',
                                }}
                              />
                            </div>
                          </div>
                        ))}
                      </div>

                      {/* Real Machine Performance + HF Link Footer */}
                      <div
                        style={{
                          display: 'flex',
                          alignItems: 'center',
                          justifyContent: 'space-between',
                          gap: 10,
                          flexWrap: 'wrap',
                          fontSize: 11.5,
                          color: 'var(--eq-ink-3)',
                        }}
                      >
                        <div>
                          {m.local_perf ? (
                            <span style={{ color: '#15803d', fontWeight: 600 }}>
                              Telemetria real neste PC: {m.local_perf.tasks_run} tarefa(s) · nota {m.local_perf.avg_quality}/100 · {m.local_perf.success_rate_pct.toFixed(0)}% sucesso · {m.local_perf.avg_duration_secs.toFixed(0)}s médios
                            </span>
                          ) : (
                            <span>Tag Ollama: <code className="mono">{m.source_ref}</code></span>
                          )}
                        </div>
                        {m.hf_repo && (
                          <a
                            href={`https://huggingface.co/${m.hf_repo}`}
                            target="_blank"
                            rel="noreferrer"
                            style={{
                              display: 'inline-flex',
                              alignItems: 'center',
                              gap: 4,
                              color: '#0066ff',
                              textDecoration: 'none',
                              fontWeight: 500,
                            }}
                          >
                            Ver no Hugging Face <ExternalLink size={11} />
                          </a>
                        )}
                      </div>
                    </div>
                  )}
                </div>
              );
            })}
          </div>
        )
      ) : (
        /* 3B. LIVE HUGGING FACE HIDDEN-GEM RADAR (1-click hf.co pull via Ollama!) */
        <div style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
          <form onSubmit={handleHfSearch} style={{ display: 'flex', gap: 8 }}>
            <div style={{ position: 'relative', flex: 1 }}>
              <Search
                size={13}
                color="var(--eq-ink-3)"
                style={{ position: 'absolute', left: 10, top: '50%', transform: 'translateY(-50%)' }}
              />
              <input
                className="eq-input"
                style={{ paddingLeft: 30, width: '100%' }}
                placeholder="Buscar qualquer GGUF no Hugging Face (ex: bonsai, seed-coder, qwen3.8, mimo, glm)…"
                value={hfQuery}
                onChange={(e) => setHfQuery(e.target.value)}
              />
            </div>
            <button type="submit" className="eq-btn primary sm" disabled={searchingHf}>
              {searchingHf ? 'Buscando…' : 'Buscar HF'}
            </button>
            {hfSearchResults && (
              <button
                type="button"
                className="eq-btn soft sm"
                onClick={() => {
                  setHfQuery('');
                  setHfSearchResults(null);
                }}
              >
                Radar
              </button>
            )}
          </form>

          <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
            {hfSearchResults
              ? `${hfSearchResults.length} modelo(s) GGUF encontrados no Hugging Face (filtrados de spam/NSFW e avaliados para sua GPU).`
              : 'Radar ao vivo do Hugging Face: ranqueado por Gem Score (aprovação real ÷ hype + contexto longo + encaixe na sua VRAM). Qualquer item instala em 1 clique via Ollama (`hf.co/...`).'}
          </div>

          <div className="st-panel">
            {gemsToDisplay.length === 0 ? (
              <div className="eq-empty" style={{ padding: 24 }}>
                Nenhum GGUF retornado agora — clique em <strong>Scores</strong> acima para sincronizar ao vivo.
              </div>
            ) : (
              gemsToDisplay.map((g) => (
                <div key={g.repo_id} className="st-row">
                  <div style={{ minWidth: 0, flex: 1 }}>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                      <span className="st-row-title">{g.display_name}</span>
                      <span
                        className="eq-pill"
                        style={{ background: 'rgba(109, 40, 217, 0.08)', color: '#6d28d9' }}
                      >
                        Gem {g.gem_score}
                      </span>
                      <span className={`eq-pill ${fitTone(g.fit)}`}>{g.fit_label}</span>
                      {g.active && <span className="eq-pill green">Ativo</span>}
                    </div>
                    <div className="st-row-sub" style={{ marginTop: 2 }}>
                      {g.why_gem_pt}
                    </div>
                    <div
                      style={{
                        display: 'flex',
                        alignItems: 'center',
                        gap: 8,
                        marginTop: 4,
                        fontSize: 11,
                        color: 'var(--eq-ink-3)',
                      }}
                    >
                      <a
                        href={`https://huggingface.co/${g.repo_id}`}
                        target="_blank"
                        rel="noreferrer"
                        className="mono"
                        style={{ color: '#0066ff', textDecoration: 'none', display: 'inline-flex', alignItems: 'center', gap: 3 }}
                      >
                        {g.repo_id} <ExternalLink size={10} />
                      </a>
                      <span>· {fmtCompact(g.downloads)} downloads</span>
                    </div>
                  </div>
                  <div style={{ display: 'flex', gap: 6, flexShrink: 0 }}>
                    {!g.active && (
                      <button
                        className="eq-btn soft sm"
                        disabled={busy === `inst_${g.ollama_pull_ref}` || job?.state === 'running'}
                        onClick={() => handleInstall(g.ollama_pull_ref, g.display_name)}
                      >
                        <Download size={12} /> {g.already_installed ? 'Usar' : 'Baixar'}
                      </button>
                    )}
                  </div>
                </div>
              ))
            )}
          </div>
        </div>
      )}
      </>
      )}
    </div>
  );
}
