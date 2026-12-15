import { useCallback, useEffect, useState } from 'react';
import {
  Activity,
  AlertTriangle,
  BookOpen,
  CheckCircle2,
  ExternalLink,
  Flame,
  Gauge,
  Layers,
  Plus,
  RefreshCw,
  ShieldCheck,
  Sparkles,
  Trash2,
  X,
} from 'lucide-react';
import {
  AttentionRadar,
  BenchmarkReport,
  ContextDietAudit,
  FilterStats,
  GatewayOverview,
  InsightsOverviewPayload,
  KaizenDashboard,
  QuotaRadarReport,
  SessionWaterfallReport,
  SsotRule,
  api,
  fmtModelName,
  fmtTime,
  fmtTokens,
} from '../api';
import {
  DailyTrendChart,
  QuadrantScatterChart,
  QualityRing,
  QuotaEtaBars,
  SessionWaterfallChart,
} from '../components/InsightCharts';
import { EconomyPanel, KaizenPanel } from '../components/EconomyKaizenPanels';

interface Props {
  refreshTick: number;
  onToast: (msg: string) => void;
}

const CATEGORIES = [
  { id: 'all', label: 'Todas' },
  { id: 'feature', label: 'Features' },
  { id: 'test', label: 'Testes' },
  { id: 'debug', label: 'Debug' },
  { id: 'refactor', label: 'Refatoração' },
  { id: 'docs_config', label: 'Docs & Config' },
];

export function InsightsView({ refreshTick, onToast }: Props) {
  const [subTab, setSubTab] = useState<'benchmark' | 'economy' | 'kaizen'>('benchmark');
  const [days, setDays] = useState<1 | 7 | 30>(7);
  const [category, setCategory] = useState<string>('all');
  const [bm, setBm] = useState<BenchmarkReport | null>(null);
  const [diet, setDiet] = useState<ContextDietAudit | null>(null);
  const [radar, setRadar] = useState<AttentionRadar | null>(null);
  const [insights, setInsights] = useState<InsightsOverviewPayload | null>(null);
  const [rules, setRules] = useState<SsotRule[]>([]);
  const [quota, setQuota] = useState<QuotaRadarReport | null>(null);
  const [filterStats, setFilterStats] = useState<FilterStats | null>(null);
  const [gateway, setGateway] = useState<GatewayOverview | null>(null);
  const [kaizen, setKaizen] = useState<KaizenDashboard | null>(null);
  const [waterfall, setWaterfall] = useState<SessionWaterfallReport | null>(null);
  const [loadingWaterfall, setLoadingWaterfall] = useState(false);
  const [loading, setLoading] = useState(true);
  const [generating, setGenerating] = useState(false);
  const [busyRule, setBusyRule] = useState<string | null>(null);

  // New SSOT rule form
  const [showNewRule, setShowNewRule] = useState(false);
  const [ruleTitle, setRuleTitle] = useState('');
  const [ruleScope, setRuleScope] = useState('global');
  const [ruleContent, setRuleContent] = useState('');

  const loadAll = useCallback(async () => {
    try {
      const [b, d, r, ins, rl, qr, fs, gw, kz] = await Promise.all([
        api.benchmarks(days, category),
        api.contextDiet(),
        api.attentionRadar(),
        api.insightsOverview(),
        api.rulesList(),
        api.quotaRadar().catch(() => null),
        api.filterStats().catch(() => null),
        api.mcpGateway().catch(() => null),
        api.kaizenDashboard().catch(() => null),
      ]);
      setBm(b);
      setDiet(d);
      setRadar(r);
      setInsights(ins);
      setRules(rl.rules);
      if (qr) setQuota(qr);
      if (fs) setFilterStats(fs);
      if (gw) setGateway(gw);
      if (kz) setKaizen(kz);
    } catch {
      // ignore transient reload errors
    } finally {
      setLoading(false);
    }
  }, [days, category]);

  const handleOpenWaterfall = async (provider: string, sessionId: string) => {
    setLoadingWaterfall(true);
    try {
      const rep = await api.sessionWaterfall(provider, sessionId);
      setWaterfall(rep);
    } catch (e) {
      onToast(e instanceof Error ? e.message : 'Não foi possível abrir Raio-X da sessão.');
    } finally {
      setLoadingWaterfall(false);
    }
  };

  useEffect(() => {
    loadAll();
  }, [loadAll, refreshTick]);

  const handleGenerate = async () => {
    setGenerating(true);
    try {
      const rep = await api.insightsGenerate(days);
      onToast(
        `Relatório gerado via ${fmtModelName(rep.generated_by_model)}! HTML pronto para abrir.`
      );
      await loadAll();
    } catch (e) {
      onToast(e instanceof Error ? e.message : 'Erro ao gerar relatório na GPU local');
    } finally {
      setGenerating(false);
    }
  };

  const handleToggleIdleAnalyst = async () => {
    if (!insights) return;
    const next = !insights.config.idle_insights_enabled;
    try {
      await api.insightsConfig({ idle_insights_enabled: next });
      onToast(
        next
          ? 'Analista Ocioso ligado (roda grátis na GPU após 10 min sem uso).'
          : 'Analista Ocioso pausado (você ainda pode gerar manualmente).'
      );
      await loadAll();
    } catch (e) {
      onToast(e instanceof Error ? e.message : 'Erro ao salvar configuração');
    }
  };

  const handleApplySuggestedRule = async (title: string, scope: string, content: string) => {
    setBusyRule(title);
    try {
      const res = await api.ruleCreate({ title, scope, content, source: 'insights' });
      onToast(res.sync?.message || `Regra "${title}" aplicada nas 3 IAs!`);
      await loadAll();
    } catch (e) {
      onToast(e instanceof Error ? e.message : 'Erro ao aplicar regra');
    } finally {
      setBusyRule(null);
    }
  };

  const handleCreateCustomRule = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!ruleTitle.trim() || !ruleContent.trim()) return;
    setBusyRule('new-rule');
    try {
      const res = await api.ruleCreate({
        title: ruleTitle.trim(),
        scope: ruleScope.trim() || 'global',
        content: ruleContent.trim(),
        source: 'user',
      });
      setRuleTitle('');
      setRuleContent('');
      setShowNewRule(false);
      onToast(res.sync?.message || 'Regra criada e sincronizada nas 3 IAs!');
      await loadAll();
    } catch (e) {
      onToast(e instanceof Error ? e.message : 'Erro ao criar regra');
    } finally {
      setBusyRule(null);
    }
  };

  const handleToggleRule = async (r: SsotRule) => {
    setBusyRule(r.id);
    try {
      await api.ruleToggle(r.id, !r.enabled);
      onToast(r.enabled ? 'Regra pausada e sincronizada.' : 'Regra ativada nas 3 IAs.');
      await loadAll();
    } catch (e) {
      onToast(e instanceof Error ? e.message : 'Erro ao atualizar regra');
    } finally {
      setBusyRule(null);
    }
  };

  const handleDeleteRule = async (id: string) => {
    setBusyRule(id);
    try {
      await api.ruleDelete(id);
      onToast('Regra removida e sincronizada nas 3 IAs.');
      await loadAll();
    } catch (e) {
      onToast(e instanceof Error ? e.message : 'Erro ao remover regra');
    } finally {
      setBusyRule(null);
    }
  };

  const handleSyncRules = async () => {
    setBusyRule('sync');
    try {
      const res = await api.rulesSync();
      onToast(res.message);
    } catch (e) {
      onToast(e instanceof Error ? e.message : 'Erro ao sincronizar regras');
    } finally {
      setBusyRule(null);
    }
  };

  if (loading && !bm) {
    return <div className="eq-empty">Calculando benchmark real e auditoria do ecossistema…</div>;
  }

  const latestReport = insights?.latest ?? null;
  const narrative = latestReport?.narrative ?? null;
  const sum = bm?.summary;

  return (
    <div>
      {/* Hero Header */}
      <div className="eq-hero">
        <div>
          <h1 className="eq-title">Insights & Benchmark</h1>
          <p className="eq-subtitle">
            Qualidade real, tokens por tarefa, dieta de contexto e recomendações do seu ecossistema.
          </p>
        </div>

        <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
          <div className="eq-tabs" role="tablist" aria-label="Janela de tempo">
            {([1, 7, 30] as const).map((d) => (
              <button
                key={d}
                className={`eq-tab ${days === d ? 'active' : ''}`}
                onClick={() => setDays(d)}
              >
                {d === 1 ? 'Hoje' : `${d} dias`}
              </button>
            ))}
          </div>

          <button
            className="eq-btn primary sm"
            disabled={generating}
            onClick={handleGenerate}
            title="Usa sua GPU local gratuita para sintetizar o relatório editorial"
          >
            <Sparkles size={14} />
            {generating ? 'Analisando na GPU…' : 'Gerar Insights agora'}
          </button>

          <a
            className="eq-btn soft sm"
            href="/api/insights/latest/html"
            target="_blank"
            rel="noreferrer"
            style={{ textDecoration: 'none' }}
          >
            <ExternalLink size={14} /> Relatório HTML
          </a>
        </div>
      </div>

      {/* v3.0 Sub-Navigation Pills */}
      <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginBottom: 18, gap: 10, flexWrap: 'wrap' }}>
        <div className="eq-seg">
          <button
            className={`eq-seg-btn ${subTab === 'benchmark' ? 'active' : ''}`}
            onClick={() => setSubTab('benchmark')}
          >
            Benchmark & Cota 5h
          </button>
          <button
            className={`eq-seg-btn ${subTab === 'economy' ? 'active' : ''}`}
            onClick={() => setSubTab('economy')}
          >
            Economia (RTK & MCP)
          </button>
          <button
            className={`eq-seg-btn ${subTab === 'kaizen' ? 'active' : ''}`}
            onClick={() => setSubTab('kaizen')}
          >
            Kaizen (PDCA & Insights)
          </button>
        </div>
        {filterStats && filterStats.tokens_saved_7d > 0 && (
          <span className="eq-pill green">
            RTK poupou {fmtTokens(filterStats.tokens_saved_7d)} tok (7d)
          </span>
        )}
      </div>

      {/* Session Waterfall X-Ray Drawer (opens on demand from any Obese Session) */}
      {(loadingWaterfall || waterfall) && (
        <section className="eq-card" style={{ borderColor: 'var(--eq-blue)' }}>
          <div className="eq-card-head" style={{ marginBottom: 10 }}>
            <div>
              <h2 className="eq-section-title">
                Raio-X Waterfall de Sessão{' '}
                {waterfall && (
                  <span className="eq-pill blue" style={{ marginLeft: 8 }}>
                    {waterfall.provider} · pico {fmtTokens(waterfall.peak_context_tokens)}
                  </span>
                )}
              </h2>
              <p className="eq-section-desc">
                {loadingWaterfall ? 'Analisando crescimento turno a turno…' : waterfall?.culprit_summary}
              </p>
            </div>
            <button className="eq-btn soft sm" onClick={() => setWaterfall(null)}>
              <X size={14} /> Fechar
            </button>
          </div>
          {waterfall && <SessionWaterfallChart turns={waterfall.turns} />}
        </section>
      )}

      {/* 4-Card KPI Hero */}
      {sum && (
        <div className="eq-kpi-grid">
          <div className="eq-kpi-card">
            <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
              <div>
                <div className="eq-kpi-label">Qualidade do Ecossistema</div>
                <div className="eq-kpi-sub" style={{ marginTop: 4 }}>
                  Fricção: <b>{sum.overall_friction_pct.toFixed(1)}%</b>
                </div>
                <div className="eq-kpi-sub">
                  GPU Local: <b>{Math.round(sum.local_avg_quality)}/100</b>
                </div>
              </div>
              <QualityRing score={sum.ecosystem_quality_score} size={56} />
            </div>
          </div>

          <div className="eq-kpi-card">
            <div className="eq-kpi-label">Tokens Médios / Tarefa</div>
            <div className="eq-kpi-value">{fmtTokens(sum.avg_tokens_per_task)}</div>
            <div className="eq-kpi-sub">
              <b>{sum.total_tasks}</b> tarefas reais em <b>{sum.total_sessions}</b> sessões
            </div>
          </div>

          <div className="eq-kpi-card">
            <div className="eq-kpi-label">Economia Local ({days === 1 ? 'Hoje' : `${days}d`})</div>
            <div className="eq-kpi-value" style={{ color: 'var(--eq-green)' }}>
              {fmtTokens(sum.total_tokens_saved)}
            </div>
            <div className="eq-kpi-sub">
              ~US$ {sum.est_usd_saved.toFixed(2)} equiv. · <b>{sum.overall_savings_pct.toFixed(1)}%</b>{' '}
              poupado ({sum.local_work_orders} WOs)
            </div>
          </div>

          <div className="eq-kpi-card">
            <div className="eq-kpi-label">Imposto Turno 0 (MCP + Regras)</div>
            <div
              className="eq-kpi-value"
              style={{
                color:
                  (diet?.total_turn0_tax_tokens ?? 0) > 25_000
                    ? 'var(--eq-red)'
                    : (diet?.total_turn0_tax_tokens ?? 0) > 12_000
                      ? 'var(--eq-amber)'
                      : 'var(--eq-ink-1)',
              }}
            >
              ~{fmtTokens(diet?.total_turn0_tax_tokens ?? 0)}
            </div>
            <div className="eq-kpi-sub">
              Queima últimas 5h: <b>{fmtTokens(diet?.five_hour_burn_total ?? 0)}</b> tok
            </div>
          </div>
        </div>
      )}

      {/* TAB 1: BENCHMARK & QUOTA 5H */}
      {subTab === 'benchmark' && (
        <>
          {/* v3.0 5-Hour Rolling Quota Radar + ETA */}
          {quota && (
            <section className="eq-card">
              <div className="eq-card-head">
                <div>
                  <h2 className="eq-section-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                    <Gauge size={17} /> Radar de Bloco 5h & Previsão de Limite (ETA)
                  </h2>
                  <p className="eq-section-desc">{quota.advice_pt}</p>
                </div>
                <span className="eq-pill green">Mais livre agora: {quota.coolest_provider}</span>
              </div>
              <QuotaEtaBars items={quota.items} />
            </section>
          )}

          {/* Pillar 5: Parallel Agent Attention Radar */}
      {radar && (
        <section className="eq-card">
          <div className="eq-card-head">
            <div>
              <h2 className="eq-section-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                <Activity size={17} /> Central de Atenção ao Vivo
              </h2>
              <p className="eq-section-desc">
                Monitore seus agentes em paralelo (Claude, Codex e Antigravity) e alertas de colisão no mesmo repositório.
              </p>
            </div>
            <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
              <span className={`eq-pill ${radar.needs_attention_count > 0 ? 'red' : 'gray'}`}>
                {radar.needs_attention_count} precisa de você
              </span>
              <span className={`eq-pill ${radar.working_count > 0 ? 'blue' : 'gray'}`}>
                {radar.working_count} rodando
              </span>
              <span className="eq-pill green">{radar.ready_count} pronto</span>
              {radar.active_work_orders > 0 && (
                <span className="eq-pill amber">{radar.active_work_orders} na fila GPU</span>
              )}
            </div>
          </div>

          {radar.collisions.length > 0 && (
            <div className="eq-callout danger" style={{ marginBottom: 14 }}>
              {radar.collisions.map((c) => (
                <div
                  key={c.repo_path}
                  style={{ display: 'flex', alignItems: 'flex-start', gap: 10, fontSize: 13 }}
                >
                  <AlertTriangle size={16} style={{ color: 'var(--eq-red)', flexShrink: 0, marginTop: 2 }} />
                  <div>
                    <strong>Colisão potencial em {c.project}:</strong> {c.session_count} agentes ativos ao mesmo tempo ({c.providers.join(' + ')}).
                    {c.dirty_files_preview.length > 0 && (
                      <div className="mono" style={{ fontSize: 11.5, marginTop: 3, color: 'var(--eq-ink-2)' }}>
                        Arquivos modificados: {c.dirty_files_preview.slice(0, 4).join(', ')}
                      </div>
                    )}
                  </div>
                </div>
              ))}
            </div>
          )}

          {radar.agents.length === 0 ? (
            <div className="eq-empty" style={{ padding: '18px 12px' }}>
              Nenhuma sessão ativa detectada nos últimos minutos.
            </div>
          ) : (
            <div className="eq-attention-strip">
              {[
                { key: 'needs_attention', title: 'Precisa de você', badge: 'red' },
                { key: 'working', title: 'Rodando agora', badge: 'blue' },
                { key: 'ready', title: 'Pronto / Ocioso', badge: 'green' },
              ].map((col) => {
                const items = radar.agents.filter((a) => a.state === col.key).slice(0, 4);
                return (
                  <div key={col.key} className="eq-attention-col">
                    <div
                      style={{
                        display: 'flex',
                        alignItems: 'center',
                        justifyContent: 'space-between',
                        marginBottom: 8,
                      }}
                    >
                      <strong style={{ fontSize: 12.5 }}>{col.title}</strong>
                      <span className={`eq-pill ${col.badge}`}>{items.length}</span>
                    </div>
                    {items.length === 0 ? (
                      <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>Tudo limpo aqui.</div>
                    ) : (
                      <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
                        {items.map((a) => (
                          <div
                            key={a.id}
                            style={{
                              background: 'var(--eq-card)',
                              borderRadius: 10,
                              padding: '9px 11px',
                              border: '1px solid var(--eq-line)',
                              fontSize: 12.5,
                            }}
                          >
                            <div style={{ display: 'flex', justifyContent: 'space-between', gap: 6 }}>
                              <strong style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                                {a.project}
                              </strong>
                              <span className="eq-pill gray" style={{ padding: '2px 7px', fontSize: 11 }}>
                                {a.provider}
                              </span>
                            </div>
                            <div style={{ color: 'var(--eq-ink-2)', fontSize: 11.5, marginTop: 3 }}>
                              {a.state_reason}
                            </div>
                            <div style={{ display: 'flex', gap: 6, marginTop: 5, flexWrap: 'wrap' }}>
                              {a.obese && (
                                <span className="eq-pill red" style={{ padding: '1px 7px', fontSize: 11 }}>
                                  Contexto obeso
                                </span>
                              )}
                              {a.dirty_files_count > 0 && (
                                <span className="eq-pill amber" style={{ padding: '1px 7px', fontSize: 11 }}>
                                  {a.dirty_files_count} arqs sujos
                                </span>
                              )}
                            </div>
                          </div>
                        ))}
                      </div>
                    )}
                  </div>
                );
              })}
            </div>
          )}
        </section>
      )}

      {/* Pillar 1: Visual Charts (Quadrant + Daily Trend) */}
      {bm && (
        <section className="eq-card">
          <div className="eq-card-head">
            <div>
              <h2 className="eq-section-title">Benchmark Visual por IA e Modelo</h2>
              <p className="eq-section-desc">
                Compare qualidade empírica (0–100) contra tokens médios por tarefa. Quanto mais alto e à esquerda, melhor o custo-benefício.
              </p>
            </div>
            <div className="eq-chip-bar" role="group" aria-label="Filtrar por categoria">
              {CATEGORIES.map((c) => (
                <button
                  key={c.id}
                  className={`eq-chip ${category === c.id ? 'active' : ''}`}
                  onClick={() => setCategory(c.id)}
                >
                  {c.label}
                </button>
              ))}
            </div>
          </div>

          <div className="eq-grid-2">
            <div>
              <div style={{ fontSize: 13, fontWeight: 600, marginBottom: 8 }}>
                Qualidade × Tokens por Tarefa
              </div>
              <QuadrantScatterChart points={bm.quadrant_points} />
            </div>
            <div>
              <div style={{ fontSize: 13, fontWeight: 600, marginBottom: 8 }}>
                Ritmo Diário (Assinaturas vs Economia Local)
              </div>
              <DailyTrendChart series={bm.daily_series} />
            </div>
          </div>
        </section>
      )}

      {/* Provider Benchmark Table + Local Model Leaderboard */}
      {bm && (
        <section className="eq-card">
          <div className="eq-card-head">
            <div>
              <h2 className="eq-section-title">Placar das IAs (Assinaturas vs GPU Local)</h2>
              <p className="eq-section-desc">
                Métricas reais extraídas dos logs do Claude, Codex, Antigravity e dos Work Orders verificados no PC.
              </p>
            </div>
          </div>

          <div className="eq-table-wrap" style={{ marginBottom: 22 }}>
            <table className="eq-table">
              <thead>
                <tr>
                  <th>Provedor</th>
                  <th className="num">Tarefas</th>
                  <th className="num">Méd. Tok/Tarefa</th>
                  <th className="num">Qualidade</th>
                  <th className="num">Cache Hit</th>
                  <th className="num">Erros Tool</th>
                  <th className="num">Queima 5h</th>
                  <th className="num">Poupado</th>
                </tr>
              </thead>
              <tbody>
                {bm.providers.map((p) => (
                  <tr key={p.provider}>
                    <td>
                      <div style={{ fontWeight: 600 }}>{p.label}</div>
                      {p.top_model && (
                        <div className="mono" style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>
                          {p.top_model}
                        </div>
                      )}
                    </td>
                    <td className="num">{p.tasks_count}</td>
                    <td className="num mono">{fmtTokens(p.avg_tokens_per_task)}</td>
                    <td className="num">
                      <ScoreBadge score={p.quality_score} />
                    </td>
                    <td className="num">{p.cache_hit_pct.toFixed(0)}%</td>
                    <td className="num">{p.tool_error_rate_pct.toFixed(1)}%</td>
                    <td className="num mono">{fmtTokens(p.five_hour_burn_tokens)}</td>
                    <td className="num" style={{ color: 'var(--eq-green)', fontWeight: 600 }}>
                      {p.tokens_saved > 0 ? `${fmtTokens(p.tokens_saved)} (~$${p.est_usd_saved.toFixed(2)})` : '—'}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>

          <div style={{ fontSize: 14, fontWeight: 600, marginBottom: 10 }}>
            Leaderboard dos Modelos Locais (Work Orders verificados)
          </div>
          {bm.local_models.length === 0 ? (
            <div className="eq-empty" style={{ padding: '16px 12px' }}>
              Nenhum Work Order registrado neste período ainda.
            </div>
          ) : (
            <div className="eq-table-wrap">
              <table className="eq-table">
                <thead>
                  <tr>
                    <th>Modelo Local</th>
                    <th className="num">WOs</th>
                    <th className="num">Verify Pass</th>
                    <th className="num">Diff Real</th>
                    <th className="num">Passos Méd.</th>
                    <th className="num">Tempo Méd.</th>
                    <th className="num">Qualidade</th>
                    <th>Melhor Em</th>
                  </tr>
                </thead>
                <tbody>
                  {bm.local_models.map((m) => (
                    <tr key={m.model}>
                      <td>
                        <strong className="mono" style={{ fontSize: 12.5 }}>
                          {fmtModelName(m.model)}
                        </strong>
                      </td>
                      <td className="num">
                        {m.work_orders}{' '}
                        <span style={{ color: 'var(--eq-ink-3)', fontSize: 11.5 }}>
                          ({m.succeeded + m.applied} ok)
                        </span>
                      </td>
                      <td className="num">{m.verify_pass_pct.toFixed(0)}%</td>
                      <td className="num">{m.real_diff_pct.toFixed(0)}%</td>
                      <td className="num">{m.avg_steps.toFixed(1)}</td>
                      <td className="num">{m.avg_duration_secs.toFixed(0)}s</td>
                      <td className="num">
                        <ScoreBadge score={m.quality_score} />
                      </td>
                      <td>
                        <span className="eq-pill gray">{humanCategory(m.best_category)}</span>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}

          {bm.projects.length > 0 && (
            <div style={{ marginTop: 22 }}>
              <div style={{ fontSize: 14, fontWeight: 600, marginBottom: 10 }}>
                Projetos mais ativos
              </div>
              <div className="eq-table-wrap">
                <table className="eq-table">
                  <thead>
                    <tr>
                      <th>Projeto</th>
                      <th className="num">Tarefas</th>
                      <th className="num">Méd. Tok/Tarefa</th>
                      <th className="num">Work Orders</th>
                      <th className="num">Qualidade</th>
                      <th>IA Principal</th>
                    </tr>
                  </thead>
                  <tbody>
                    {bm.projects.slice(0, 6).map((pr) => (
                      <tr key={pr.project}>
                        <td>
                          <strong>{pr.project}</strong>
                        </td>
                        <td className="num">{pr.tasks}</td>
                        <td className="num mono">{fmtTokens(pr.avg_tokens_per_task)}</td>
                        <td className="num">{pr.work_orders}</td>
                        <td className="num">
                          <ScoreBadge score={pr.avg_quality} />
                        </td>
                        <td>
                          <span className="eq-pill gray">{pr.top_provider}</span>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </div>
          )}
        </section>
      )}

          {diet && diet.obese_sessions.length > 0 && (
            <section className="eq-card">
              <div className="eq-card-head">
                <div>
                  <h2 className="eq-section-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                    <Flame size={17} /> Sessões Obesas (&gt;120k contexto)
                  </h2>
                  <p className="eq-section-desc">
                    Clique em &quot;Raio-X Turnos&quot; para abrir o gráfico Waterfall e ver exatamente qual leitura ou comando inflou o contexto.
                  </p>
                </div>
              </div>
              <div className="eq-settings-group">
                {diet.obese_sessions.slice(0, 5).map((s) => (
                  <div key={`${s.provider}-${s.session_id}`} className="eq-settings-row">
                    <div>
                      <div className="eq-row-name">
                        {s.project}{' '}
                        <span className="eq-pill gray" style={{ marginLeft: 6 }}>{s.provider}</span>
                        <span className="eq-pill red" style={{ marginLeft: 6 }}>
                          pico {fmtTokens(s.peak_context_tokens)} tok
                        </span>
                      </div>
                      <div className="eq-row-hint">{s.recommendation}</div>
                    </div>
                    <button
                      className="eq-btn soft sm"
                      onClick={() => handleOpenWaterfall(s.provider, s.session_id)}
                    >
                      Raio-X Turnos
                    </button>
                  </div>
                ))}
              </div>
            </section>
          )}
        </>
      )}

      {/* TAB 2: ECONOMIA (RTK CLI FILTER & META-MCP GATEWAY) */}
      {subTab === 'economy' && (
        <EconomyPanel
          filterStats={filterStats}
          gateway={gateway}
          diet={diet}
          onRefresh={loadAll}
          onToast={onToast}
          onOpenWaterfall={handleOpenWaterfall}
        />
      )}

      {/* TAB 3: KAIZEN (PDCA, DISTILLER, AUTORESEARCH, /INSIGHTS & SSOT) */}
      {subTab === 'kaizen' && (
        <>
          <KaizenPanel kaizen={kaizen} onRefresh={loadAll} onToast={onToast} />

          {/* Pillar 2: Editorial /insights Report + Idle Analyst */}
      <section className="eq-card">
        <div className="eq-card-head">
          <div>
            <h2 className="eq-section-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
              <BookOpen size={17} /> Relatório Editorial (estilo /insights)
            </h2>
            <p className="eq-section-desc">
              {latestReport
                ? `Última síntese às ${fmtTime(latestReport.created_at)} via ${fmtModelName(latestReport.generated_by_model)} (${latestReport.trigger_source === 'idle_auto' ? 'Automático Ocioso' : 'Manual'}).`
                : 'Ainda não gerado — clique em "Gerar Insights agora" ou aguarde o Analista Ocioso na GPU gratuita.'}
            </p>
          </div>

          <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
            {insights && (
              <button
                className={`eq-btn sm ${insights.config.idle_insights_enabled ? 'green' : 'soft'}`}
                onClick={handleToggleIdleAnalyst}
                title="Roda automaticamente só quando o PC estiver ocioso >=10 min, GPU <25% e fila vazia (máx. 1x a cada 6h)"
              >
                <ShieldCheck size={14} />
                Analista Ocioso: {insights.config.idle_insights_enabled ? 'Ativo' : 'Pausado'}
              </button>
            )}
            <a
              className="eq-btn soft sm"
              href="/api/insights/latest/html"
              target="_blank"
              rel="noreferrer"
              style={{ textDecoration: 'none' }}
            >
              <ExternalLink size={14} /> Abrir HTML
            </a>
          </div>
        </div>

        {!narrative ? (
          <div className="eq-callout editorial" style={{ textAlign: 'center', padding: '28px 20px' }}>
            <div style={{ fontSize: 15, fontWeight: 600, marginBottom: 6 }}>
              Pronto para sintetizar seus dados reais na GPU gratuita
            </div>
            <p style={{ margin: '0 0 14px', fontSize: 13.5, color: 'var(--eq-ink-2)' }}>
              O Equinox cruza seus logs do Claude, Codex, Antigravity e Work Orders locais para gerar
              dicas de fluxo, regras prontas e um relatório HTML visual sem gastar 1 token pago.
            </p>
            <button className="eq-btn primary" disabled={generating} onClick={handleGenerate}>
              <Sparkles size={15} />
              {generating ? 'Gerando síntese local…' : 'Gerar 1º Relatório de Insights agora'}
            </button>
          </div>
        ) : (
          <div style={{ display: 'flex', flexDirection: 'column', gap: 18 }}>
            <div className="eq-callout editorial">
              <div style={{ fontSize: 16, fontWeight: 700, marginBottom: 8 }}>
                {narrative.headline}
              </div>
              <ul style={{ margin: 0, paddingLeft: 18, fontSize: 13.5, color: 'var(--eq-ink-2)' }}>
                {narrative.at_a_glance.map((line, i) => (
                  <li key={i} style={{ marginBottom: 4 }}>
                    {line}
                  </li>
                ))}
              </ul>
            </div>

            <div className="eq-grid-2">
              <div>
                <div style={{ fontSize: 13.5, fontWeight: 600, marginBottom: 8, color: 'var(--eq-green)' }}>
                  O que está voando
                </div>
                <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                  {narrative.whats_working.map((w, i) => (
                    <div key={i} className="eq-editorial-card">
                      <div style={{ display: 'flex', justifyContent: 'space-between', gap: 8 }}>
                        <h4>{w.title}</h4>
                        <span className="eq-pill green">{w.metric}</span>
                      </div>
                      <p>{w.detail}</p>
                    </div>
                  ))}
                </div>
              </div>

              <div>
                <div style={{ fontSize: 13.5, fontWeight: 600, marginBottom: 8, color: 'var(--eq-amber)' }}>
                  Onde há fricção
                </div>
                <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                  {narrative.friction_patterns.map((f, i) => (
                    <div key={i} className="eq-editorial-card">
                      <div style={{ display: 'flex', justifyContent: 'space-between', gap: 8 }}>
                        <h4>{f.title}</h4>
                        <span
                          className={`eq-pill ${
                            f.severity === 'high' ? 'red' : f.severity === 'medium' ? 'amber' : 'gray'
                          }`}
                        >
                          {f.affected_provider}
                        </span>
                      </div>
                      <p>{f.detail}</p>
                      <p style={{ marginTop: 6, color: 'var(--eq-ink-1)', fontWeight: 500 }}>
                        Ação: {f.fix}
                      </p>
                    </div>
                  ))}
                </div>
              </div>
            </div>

            {narrative.rule_suggestions.length > 0 && (
              <div>
                <div style={{ fontSize: 13.5, fontWeight: 600, marginBottom: 8 }}>
                  Regras sugeridas (aplique em 1 clique nas 3 IAs)
                </div>
                <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                  {narrative.rule_suggestions.map((rs, i) => (
                    <div
                      key={i}
                      className="eq-editorial-card"
                      style={{
                        display: 'flex',
                        alignItems: 'flex-start',
                        justifyContent: 'space-between',
                        gap: 14,
                        flexWrap: 'wrap',
                      }}
                    >
                      <div style={{ flex: 1, minWidth: 240 }}>
                        <h4>
                          {rs.title}{' '}
                          <span className="eq-pill gray" style={{ marginLeft: 6 }}>
                            {rs.scope}
                          </span>
                        </h4>
                        <p style={{ color: 'var(--eq-ink-1)' }}>{rs.rule_text}</p>
                        <p style={{ marginTop: 4, fontSize: 12 }}>{rs.rationale}</p>
                      </div>
                      <button
                        className="eq-btn primary sm"
                        disabled={busyRule === rs.title}
                        onClick={() => handleApplySuggestedRule(rs.title, rs.scope, rs.rule_text)}
                      >
                        <CheckCircle2 size={13} />
                        {busyRule === rs.title ? 'Aplicando…' : 'Aplicar nas 3 IAs'}
                      </button>
                    </div>
                  ))}
                </div>
              </div>
            )}

            {(narrative.code_and_flow_tips.length > 0 || narrative.on_the_horizon.length > 0) && (
              <div className="eq-grid-2">
                <div>
                  <div style={{ fontSize: 13.5, fontWeight: 600, marginBottom: 8 }}>
                    Dicas de Fluxo & Código
                  </div>
                  <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                    {narrative.code_and_flow_tips.map((t, i) => (
                      <div key={i} className="eq-editorial-card">
                        <div style={{ display: 'flex', justifyContent: 'space-between', gap: 8 }}>
                          <h4>{t.title}</h4>
                          <span className="eq-pill blue">{t.impact}</span>
                        </div>
                        <p>{t.detail}</p>
                      </div>
                    ))}
                  </div>
                </div>
                <div>
                  <div style={{ fontSize: 13.5, fontWeight: 600, marginBottom: 8 }}>No Horizonte</div>
                  <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                    {narrative.on_the_horizon.map((h, i) => (
                      <div key={i} className="eq-editorial-card">
                        <h4>{h.title}</h4>
                        <p>{h.detail}</p>
                      </div>
                    ))}
                  </div>
                </div>
              </div>
            )}
          </div>
        )}
      </section>

      {/* Pillar 4: Single Source of Truth (SSOT) Rules Manager */}
      <section className="eq-card">
        <div className="eq-card-head">
          <div>
            <h2 className="eq-section-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
              <Layers size={17} /> Fonte Única de Regras (SSOT — Claude · Codex · Gemini)
            </h2>
            <p className="eq-section-desc">
              Escreva uma vez e sincronize automaticamente em <code>CLAUDE.md</code>, <code>AGENTS.md</code> e <code>GEMINI.md</code>.
            </p>
          </div>
          <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
            <button
              className="eq-btn soft sm"
              disabled={busyRule === 'sync'}
              onClick={handleSyncRules}
            >
              <RefreshCw size={13} /> Sincronizar agora
            </button>
            <button
              className="eq-btn primary sm"
              onClick={() => setShowNewRule((v) => !v)}
            >
              <Plus size={14} /> Nova regra
            </button>
          </div>
        </div>

        {showNewRule && (
          <form
            onSubmit={handleCreateCustomRule}
            style={{
              background: 'var(--eq-subtle)',
              borderRadius: 'var(--eq-r-md)',
              padding: 16,
              marginBottom: 16,
            }}
          >
            <div className="eq-grid-2">
              <div className="eq-field">
                <label className="eq-label">Título curto</label>
                <input
                  className="eq-input"
                  placeholder="Ex: Sempre rodar Vitest com --maxWorkers=2"
                  value={ruleTitle}
                  onChange={(e) => setRuleTitle(e.target.value)}
                  required
                />
              </div>
              <div className="eq-field">
                <label className="eq-label">Escopo</label>
                <input
                  className="eq-input"
                  placeholder="global ou nome do projeto"
                  value={ruleScope}
                  onChange={(e) => setRuleScope(e.target.value)}
                />
              </div>
            </div>
            <div className="eq-field">
              <label className="eq-label">Instrução para todas as suas IAs</label>
              <textarea
                className="eq-textarea"
                rows={3}
                placeholder="Descreva a regra objetiva que Claude, Codex e Antigravity devem seguir..."
                value={ruleContent}
                onChange={(e) => setRuleContent(e.target.value)}
                required
              />
            </div>
            <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
              <button
                type="button"
                className="eq-btn soft sm"
                onClick={() => setShowNewRule(false)}
              >
                Cancelar
              </button>
              <button
                type="submit"
                className="eq-btn primary sm"
                disabled={busyRule === 'new-rule'}
              >
                Salvar e aplicar nas 3 IAs
              </button>
            </div>
          </form>
        )}

        {rules.length === 0 ? (
          <div className="eq-empty" style={{ padding: '18px 12px' }}>
            Nenhuma regra personalizada ainda. Crie uma acima ou clique em &quot;Aplicar nas 3 IAs&quot; em uma sugestão do relatório.
          </div>
        ) : (
          <div className="eq-settings-group">
            {rules.map((r) => (
              <div key={r.id} className="eq-settings-row">
                <div style={{ flex: 1, minWidth: 0 }}>
                  <div className="eq-row-name">
                    {r.title}
                    <span className="eq-pill gray" style={{ marginLeft: 8 }}>
                      {r.scope}
                    </span>
                    <span className={`eq-pill ${r.enabled ? 'green' : 'amber'}`} style={{ marginLeft: 6 }}>
                      {r.enabled ? 'Ativa nas 3 IAs' : 'Pausada'}
                    </span>
                  </div>
                  <div className="eq-row-hint" style={{ whiteSpace: 'pre-wrap' }}>
                    {r.content}
                  </div>
                </div>
                <div style={{ display: 'flex', gap: 6, flexShrink: 0 }}>
                  <button
                    className="eq-btn soft sm"
                    disabled={busyRule === r.id}
                    onClick={() => handleToggleRule(r)}
                  >
                    {r.enabled ? 'Pausar' : 'Ativar'}
                  </button>
                  <button
                    className="eq-btn danger sm"
                    disabled={busyRule === r.id}
                    onClick={() => handleDeleteRule(r.id)}
                    title="Remover regra"
                  >
                    <Trash2 size={13} />
                  </button>
                </div>
              </div>
            ))}
          </div>
        )}
      </section>
        </>
      )}
    </div>
  );
}

function ScoreBadge({ score }: { score: number }) {
  const n = Math.round(score);
  const cls = n >= 75 ? 'high' : n >= 50 ? 'mid' : 'low';
  return <span className={`eq-score-badge ${cls}`}>{n}/100</span>;
}

function humanCategory(cat: string): string {
  switch (cat) {
    case 'feature':
      return 'Features';
    case 'test':
      return 'Testes';
    case 'debug':
      return 'Debug';
    case 'refactor':
      return 'Refatoração';
    case 'docs_config':
      return 'Docs & Config';
    default:
      return 'Geral';
  }
}
