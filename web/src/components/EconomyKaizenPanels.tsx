import { useState } from 'react';
import {
  CheckCircle2,
  Cpu,
  FlaskConical,
  Play,
  RefreshCw,
  RotateCcw,
  ShieldCheck,
  Sparkles,
  Terminal,
  Trophy,
  Wand2,
} from 'lucide-react';
import {
  ContextDietAudit,
  DistillCorrectionsResponse,
  FilterExecution,
  FilterStats,
  GatewayOverview,
  KaizenDashboard,
  api,
  fmtModelName,
  fmtTime,
  fmtTokens,
} from '../api';
import { KaizenWeeklyChart, Turn0DietBars } from './InsightCharts';

interface EconomyProps {
  filterStats: FilterStats | null;
  gateway: GatewayOverview | null;
  diet: ContextDietAudit | null;
  onRefresh: () => Promise<void>;
  onToast: (msg: string) => void;
  onOpenWaterfall: (provider: string, sessionId: string) => void;
}

export function EconomyPanel({
  filterStats,
  gateway,
  diet,
  onRefresh,
  onToast,
  onOpenWaterfall,
}: EconomyProps) {
  const [testCmd, setTestCmd] = useState('git status');
  const [testCwd, setTestCwd] = useState('');
  const [preview, setPreview] = useState<FilterExecution | null>(null);
  const [busy, setBusy] = useState<string | null>(null);

  async function handleToggleFilter() {
    if (!filterStats) return;
    setBusy('toggle-filter');
    try {
      const next = !filterStats.cli_filter_enabled;
      await api.filterConfig(next);
      onToast(
        next
          ? 'Filtro CLI estilo RTK ativado nos hooks (0 GPU · <5ms).'
          : 'Filtro CLI RTK pausado.'
      );
      await onRefresh();
    } catch (e) {
      onToast(e instanceof Error ? e.message : 'Erro ao alternar filtro.');
    } finally {
      setBusy(null);
    }
  }

  async function handleTestFilter(e: React.FormEvent) {
    e.preventDefault();
    if (!testCmd.trim()) return;
    setBusy('preview');
    try {
      const res = await api.filterPreview(testCmd.trim(), testCwd.trim() || undefined);
      setPreview(res);
      onToast(
        `Filtro reduziu ${res.result.reduction_pct.toFixed(0)}% (~${res.result.tokens_saved} tokens poupados).`
      );
      await onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Falha ao executar comando.');
    } finally {
      setBusy(null);
    }
  }

  async function handleAbsorb(provider: string) {
    setBusy(`absorb-${provider}`);
    try {
      const res = await api.mcpGatewayAbsorb(provider);
      onToast(res.message);
      await onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao absorver MCPs.');
    } finally {
      setBusy(null);
    }
  }

  async function handleRestore(provider: string) {
    setBusy(`restore-${provider}`);
    try {
      const res = await api.mcpGatewayRestore(provider);
      onToast(res.message);
      await onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao restaurar MCPs.');
    } finally {
      setBusy(null);
    }
  }

  async function handleIndexServer(id: string) {
    setBusy(`idx-${id}`);
    try {
      const res = await api.mcpGatewayIndex(id);
      onToast(`Servidor indexado: ${res.tool_count} ferramentas catalogadas para busca lazy!`);
      await onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Não foi possível indexar este servidor.');
    } finally {
      setBusy(null);
    }
  }

  return (
    <div>
      {/* 1. Native RTK-style CLI Token Killer */}
      <section className="eq-card">
        <div className="eq-card-head">
          <div>
            <h2 className="eq-section-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
              <Terminal size={17} /> Filtro CLI Determinístico (estilo RTK · 0 GPU · &lt;5ms)
            </h2>
            <p className="eq-section-desc">
              Limpa ruído de <code>git status/diff</code>, <code>vitest</code>, <code>cargo</code> e logs de build antes de chegarem no contexto pago, preservando 100% dos erros e stack traces.
            </p>
          </div>
          <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
            {filterStats && (
              <>
                <span className="eq-pill green">
                  7d: {fmtTokens(filterStats.tokens_saved_7d)} tok ({filterStats.commands_7d} cmds)
                </span>
                <button
                  className={`eq-btn sm ${filterStats.cli_filter_enabled ? 'green' : 'soft'}`}
                  disabled={busy === 'toggle-filter'}
                  onClick={handleToggleFilter}
                >
                  <ShieldCheck size={14} />
                  Auto-Filtro nos Hooks: {filterStats.cli_filter_enabled ? 'Ativo' : 'Pausado'}
                </button>
              </>
            )}
          </div>
        </div>

        <form onSubmit={handleTestFilter} style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
          <input
            className="eq-input mono"
            style={{ flex: 2, minWidth: 220 }}
            value={testCmd}
            onChange={(e) => setTestCmd(e.target.value)}
            placeholder="Ex: git status  ou  cargo check  ou  npx vitest run"
          />
          <input
            className="eq-input mono"
            style={{ flex: 1, minWidth: 160 }}
            value={testCwd}
            onChange={(e) => setTestCwd(e.target.value)}
            placeholder="Pasta opcional"
          />
          <button type="submit" className="eq-btn primary sm" disabled={busy === 'preview'}>
            <Play size={13} /> {busy === 'preview' ? 'Filtrando…' : 'Testar economia agora'}
          </button>
        </form>

        {preview && (
          <div style={{ marginTop: 14 }}>
            <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap', marginBottom: 8 }}>
              <span className="eq-pill green">-{preview.result.reduction_pct.toFixed(1)}% tamanho</span>
              <span className="eq-pill blue mono">
                {preview.result.est_raw_tokens} → {preview.result.est_filtered_tokens} tokens (~{preview.result.tokens_saved} poupados)
              </span>
              <span className="eq-pill gray">categoria: {preview.result.category}</span>
            </div>
            <div className="eq-code-box" style={{ maxHeight: 210, overflowY: 'auto' }}>
              {preview.result.filtered_output || '(saída vazia)'}
            </div>
          </div>
        )}
      </section>

      {/* 2. Meta-MCP Gateway (Lazy Tool Loading) */}
      {gateway && (
        <section className="eq-card">
          <div className="eq-card-head">
            <div>
              <h2 className="eq-section-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                <Sparkles size={17} color="var(--eq-blue)" /> Meta-MCP Gateway (Lazy Tool Loading)
              </h2>
              <p className="eq-section-desc">
                Esconde dezenas de MCPs por trás de 3 meta-ferramentas (<code>equinox_mcp_search</code>, <code>schema</code>, <code>call</code>) com backup automático e restauração em 1 clique.
              </p>
            </div>
            <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
              <span className="eq-pill red">
                Turno 0 atual: ~{fmtTokens(gateway.current_eager_turn0_tokens)} tok
              </span>
              <span className="eq-pill green">
                Com Gateway: ~{fmtTokens(gateway.gateway_meta_tokens)} tok
              </span>
            </div>
          </div>

          <div className="eq-callout editorial" style={{ marginBottom: 14, fontSize: 13 }}>
            <strong>Economia potencial imediata:</strong> absorvendo os servidores ociosos abaixo, você libera até{' '}
            <b>~{fmtTokens(gateway.potential_additional_savings)} tokens</b> em CADA início de sessão — mantendo 100% dos servidores acessíveis sob demanda.
            {gateway.saved_turn0_tokens > 0 && (
              <span>
                {' '}
                (Já poupando <b>~{fmtTokens(gateway.saved_turn0_tokens)} tok/sessão</b> em {gateway.absorbed_servers} servidores absorvidos!)
              </span>
            )}
          </div>

          <div className="eq-settings-group" style={{ marginBottom: 16 }}>
            {gateway.providers.map((p) => (
              <div key={p.provider} className="eq-settings-row">
                <div>
                  <div className="eq-row-name">
                    {p.label}{' '}
                    <span className={`eq-pill ${p.eager_count >= 12 ? 'red' : 'gray'}`} style={{ marginLeft: 6 }}>
                      {p.eager_count} MCPs ativos (~{fmtTokens(p.eager_tokens_est)} tok)
                    </span>
                    {p.absorbed_count > 0 && (
                      <span className="eq-pill green" style={{ marginLeft: 6 }}>
                        {p.absorbed_count} no Gateway (-{fmtTokens(p.saved_tokens_est)} tok)
                      </span>
                    )}
                  </div>
                  <div className="eq-row-hint mono" style={{ fontSize: 11.5 }}>
                    {p.config_path}
                  </div>
                </div>
                <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                  {p.eager_count > 0 && (
                    <button
                      className="eq-btn primary sm"
                      disabled={busy === `absorb-${p.provider}`}
                      onClick={() => handleAbsorb(p.provider)}
                    >
                      {busy === `absorb-${p.provider}` ? 'Absorvendo…' : 'Absorver no Gateway (Backup Auto)'}
                    </button>
                  )}
                  {p.absorbed_count > 0 && (
                    <button
                      className="eq-btn soft sm"
                      disabled={busy === `restore-${p.provider}`}
                      onClick={() => handleRestore(p.provider)}
                    >
                      <RotateCcw size={13} /> Restaurar
                    </button>
                  )}
                </div>
              </div>
            ))}
          </div>

          {gateway.servers.length > 0 && (
            <details>
              <summary className="eq-disclosure-btn">
                Ver catálogo de {gateway.servers.length} servidores MCP descobertos ({gateway.indexed_tools} tools indexadas)
              </summary>
              <div className="eq-settings-group" style={{ marginTop: 10 }}>
                {gateway.servers.slice(0, 24).map((s) => (
                  <div key={s.id} className="eq-settings-row">
                    <div>
                      <div className="eq-row-name mono" style={{ fontSize: 12.5 }}>
                        {s.name}{' '}
                        <span className="eq-pill gray" style={{ marginLeft: 6 }}>
                          {s.source_provider} · {s.transport}
                        </span>
                        {s.absorbed && (
                          <span className="eq-pill green" style={{ marginLeft: 6 }}>
                            Lazy no Gateway
                          </span>
                        )}
                      </div>
                      <div className="eq-row-hint">
                        {s.tool_count > 0 ? `${s.tool_count} ferramentas indexadas` : 'Ainda não indexado (busca básica ativa)'}
                      </div>
                    </div>
                    <button
                      className="eq-btn soft sm"
                      disabled={busy === `idx-${s.id}`}
                      onClick={() => handleIndexServer(s.id)}
                    >
                      <RefreshCw size={12} /> {busy === `idx-${s.id}` ? 'Indexando…' : 'Indexar Tools'}
                    </button>
                  </div>
                ))}
              </div>
            </details>
          )}
        </section>
      )}

      {/* 3. Context Diet & Obese Sessions with Waterfall X-Ray button */}
      {diet && (
        <section className="eq-card">
          <div className="eq-card-head">
            <div>
              <h2 className="eq-section-title">Dieta de Contexto & Sessões Obesas</h2>
              <p className="eq-section-desc">{diet.top_recommendation}</p>
            </div>
          </div>
          <Turn0DietBars providers={diet.providers} />
          {diet.obese_sessions.length > 0 && (
            <div style={{ marginTop: 16 }}>
              <div style={{ fontSize: 13.5, fontWeight: 600, marginBottom: 8 }}>
                Sessões Obesas (&gt;120k contexto) — clique em Raio-X para ver qual turno explodiu o contexto
              </div>
              <div className="eq-settings-group">
                {diet.obese_sessions.slice(0, 6).map((s) => (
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
                      onClick={() => onOpenWaterfall(s.provider, s.session_id)}
                    >
                      Raio-X Turnos
                    </button>
                  </div>
                ))}
              </div>
            </div>
          )}
        </section>
      )}
    </div>
  );
}

interface KaizenProps {
  kaizen: KaizenDashboard | null;
  onRefresh: () => Promise<void>;
  onToast: (msg: string) => void;
}

export function KaizenPanel({ kaizen, onRefresh, onToast }: KaizenProps) {
  const [busy, setBusy] = useState<string | null>(null);
  const [distilled, setDistilled] = useState<DistillCorrectionsResponse | null>(null);
  const [showNewExp, setShowNewExp] = useState(false);
  const [expTitle, setExpTitle] = useState('');
  const [expHyp, setExpHyp] = useState('');
  const [expRule, setExpRule] = useState('');

  async function handleCreateExperiment(e: React.FormEvent) {
    e.preventDefault();
    if (!expTitle.trim() || !expHyp.trim()) return;
    setBusy('new-exp');
    try {
      await api.kaizenCreateExperiment({
        title: expTitle.trim(),
        hypothesis: expHyp.trim(),
        kind: expRule.trim() ? 'rule_ssot' : 'workflow',
        rule_content: expRule.trim() || undefined,
      });
      setExpTitle('');
      setExpHyp('');
      setExpRule('');
      setShowNewExp(false);
      onToast('Experimento Kaizen iniciado com baseline automático capturado!');
      await onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao criar experimento.');
    } finally {
      setBusy(null);
    }
  }

  async function handleEvaluate() {
    setBusy('eval');
    try {
      await api.kaizenEvaluate();
      onToast('Experimentos Kaizen reavaliados contra métricas reais!');
      await onRefresh();
    } finally {
      setBusy(null);
    }
  }

  async function handleRevert(id: string) {
    setBusy(`rev-${id}`);
    try {
      await api.kaizenRevert(id);
      onToast('Experimento revertido e regra SSOT pausada nas 3 IAs.');
      await onRefresh();
    } finally {
      setBusy(null);
    }
  }

  async function handleDistill() {
    setBusy('distill');
    try {
      const res = await api.kaizenDistillCorrections();
      setDistilled(res);
      onToast(
        `${res.corrections_found} correções analisadas em ${res.scanned_sessions} sessões (${res.proposals.length} propostas prontas)!`
      );
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao destilar correções.');
    } finally {
      setBusy(null);
    }
  }

  async function handleApplyProposalAsKaizen(p: { title: string; scope: string; kind: string; rule_text: string; rationale: string }) {
    setBusy(`prop-${p.title}`);
    try {
      await api.kaizenCreateExperiment({
        title: p.title,
        kind: p.kind,
        hypothesis: p.rationale,
        rule_content: p.rule_text,
        rule_scope: p.scope,
      });
      onToast(`Proposta "${p.title}" aplicada nas 3 IAs como Experimento Kaizen rastreado!`);
      await onRefresh();
    } finally {
      setBusy(null);
    }
  }

  async function handleBrainHygiene() {
    setBusy('hygiene');
    try {
      const res = await api.kaizenBrainHygiene();
      onToast(res.message);
      await onRefresh();
    } finally {
      setBusy(null);
    }
  }

  async function handleRunAutoResearch() {
    setBusy('ar');
    try {
      const res = await api.autoresearchRun();
      onToast(`AutoResearch concluído! Vencedor na sua GPU: ${fmtModelName(res.winner_model)}`);
      await onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Falha ao rodar AutoResearch (verifique se o Ollama está aberto).');
    } finally {
      setBusy(null);
    }
  }

  async function handleActivateWinner(modelName: string) {
    setBusy('activate-winner');
    try {
      const prov = await api.providers();
      await api.updateLocalConfig({ ...prov.local_engine_config, model: modelName });
      onToast(`Modelo vencedor ${fmtModelName(modelName)} ativado como sua IA local!`);
      await onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao ativar modelo.');
    } finally {
      setBusy(null);
    }
  }

  return (
    <div>
      {/* 1. Weekly Kaizen Efficiency Curve + PDCA Experiments */}
      <section className="eq-card">
        <div className="eq-card-head">
          <div>
            <h2 className="eq-section-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
              <FlaskConical size={17} /> Motor Kaizen (Ciclo PDCA: Antes × Depois)
            </h2>
            <p className="eq-section-desc">
              {kaizen?.efficiency_streak_label || 'Acompanhe a queda real de tokens/tarefa semana a semana e valide cada melhoria.'}
            </p>
          </div>
          <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
            <button className="eq-btn soft sm" disabled={busy === 'hygiene'} onClick={handleBrainHygiene}>
              <Wand2 size={13} /> {busy === 'hygiene' ? 'Limpando…' : 'Higiene da Memória'}
            </button>
            <button className="eq-btn soft sm" disabled={busy === 'eval'} onClick={handleEvaluate}>
              <RefreshCw size={13} /> Reavaliar PDCA
            </button>
            <button className="eq-btn primary sm" onClick={() => setShowNewExp((v) => !v)}>
              Novo Experimento
            </button>
          </div>
        </div>

        {kaizen && (
          <div className="eq-grid-2" style={{ marginBottom: 18 }}>
            <div>
              <div style={{ fontSize: 13, fontWeight: 600, marginBottom: 6 }}>
                Curva Semanal (Tokens Médios/Tarefa · Qualidade)
              </div>
              <KaizenWeeklyChart weeks={kaizen.weekly_trend} />
            </div>
            <div style={{ display: 'flex', flexDirection: 'column', justifyContent: 'center', gap: 10 }}>
              <div className="eq-callout good" style={{ fontSize: 13 }}>
                <strong>Resumo PDCA:</strong>{' '}
                <b>{kaizen.validated_count}</b> validados · <b>{kaizen.active_count}</b> em observação ·{' '}
                <b>{kaizen.regressed_count}</b> regressões.
              </div>
              <div className="eq-callout" style={{ fontSize: 13 }}>
                <strong>Economia Filtro CLI (7d):</strong>{' '}
                <b>{fmtTokens(kaizen.cli_filter_tokens_saved_7d)}</b> tokens em{' '}
                <b>{kaizen.cli_filter_commands_7d}</b> comandos filtrados.
              </div>
            </div>
          </div>
        )}

        {showNewExp && (
          <form
            onSubmit={handleCreateExperiment}
            style={{
              background: 'var(--eq-subtle)',
              borderRadius: 'var(--eq-r-md)',
              padding: 15,
              marginBottom: 16,
            }}
          >
            <div className="eq-grid-2">
              <div className="eq-field">
                <label className="eq-label">O que vamos testar?</label>
                <input
                  className="eq-input"
                  placeholder="Ex: Compactar sessão ao cruzar 100k tokens"
                  value={expTitle}
                  onChange={(e) => setExpTitle(e.target.value)}
                  required
                />
              </div>
              <div className="eq-field">
                <label className="eq-label">Hipótese esperada</label>
                <input
                  className="eq-input"
                  placeholder="Ex: Reduzir tokens/tarefa em -25% sem cair qualidade"
                  value={expHyp}
                  onChange={(e) => setExpHyp(e.target.value)}
                  required
                />
              </div>
            </div>
            <div className="eq-field">
              <label className="eq-label">Regra SSOT opcional (sincroniza automaticamente nas 3 IAs e permite rollback em 1 clique)</label>
              <textarea
                className="eq-textarea"
                rows={2}
                placeholder="Deixe vazio se for experimento manual, ou escreva a instrução exata para Claude/Codex/Gemini..."
                value={expRule}
                onChange={(e) => setExpRule(e.target.value)}
              />
            </div>
            <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
              <button type="button" className="eq-btn soft sm" onClick={() => setShowNewExp(false)}>
                Cancelar
              </button>
              <button type="submit" className="eq-btn primary sm" disabled={busy === 'new-exp'}>
                Iniciar Experimento (Capturar Baseline)
              </button>
            </div>
          </form>
        )}

        {kaizen && kaizen.experiments.length > 0 ? (
          <div className="eq-settings-group">
            {kaizen.experiments.map((exp) => {
              const badgeCls =
                exp.status === 'validated'
                  ? 'green'
                  : exp.status === 'regressed'
                    ? 'red'
                    : exp.status === 'reverted'
                      ? 'gray'
                      : 'blue';
              return (
                <div key={exp.id} className="eq-settings-row">
                  <div style={{ flex: 1, minWidth: 0 }}>
                    <div className="eq-row-name">
                      {exp.title}{' '}
                      <span className={`eq-pill ${badgeCls}`} style={{ marginLeft: 6 }}>
                        {exp.status === 'validated'
                          ? 'Validado'
                          : exp.status === 'regressed'
                            ? 'Regressão'
                            : exp.status === 'reverted'
                              ? 'Revertido'
                              : 'Em medição'}
                      </span>
                    </div>
                    <div className="eq-row-hint">
                      Baseline: <span className="mono">{fmtTokens(exp.baseline_avg_tokens)} tok/tarefa · Q{Math.round(exp.baseline_quality)}</span> → Atual:{' '}
                      <span className="mono">{fmtTokens(exp.current_avg_tokens)} · Q{Math.round(exp.current_quality)}</span> ({exp.delta_tokens_pct > 0 ? '+' : ''}
                      {exp.delta_tokens_pct.toFixed(1)}% tok)
                    </div>
                    <div style={{ fontSize: 12, color: 'var(--eq-ink-2)', marginTop: 3 }}>
                      {exp.verdict_note}
                    </div>
                  </div>
                  {exp.status !== 'reverted' && (
                    <button
                      className="eq-btn soft sm"
                      disabled={busy === `rev-${exp.id}`}
                      onClick={() => handleRevert(exp.id)}
                    >
                      <RotateCcw size={13} /> Reverter
                    </button>
                  )}
                </div>
              );
            })}
          </div>
        ) : (
          <div className="eq-empty" style={{ padding: '14px 8px' }}>
            Nenhum experimento Kaizen registrado ainda — crie um acima ou aplique uma regra do Destilador de Correções abaixo!
          </div>
        )}
      </section>

      {/* 2. Correction Distiller (Hermes /learn style) */}
      <section className="eq-card">
        <div className="eq-card-head">
          <div>
            <h2 className="eq-section-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
              <Sparkles size={17} /> Destilador de Correções (estilo Hermes /learn)
            </h2>
            <p className="eq-section-desc">
              Lê seus momentos reais de correção nas conversas com Claude e Codex e propõe Regras SSOT / Skills para você nunca repetir o mesmo aviso.
            </p>
          </div>
          <button className="eq-btn primary sm" disabled={busy === 'distill'} onClick={handleDistill}>
            <Sparkles size={13} /> {busy === 'distill' ? 'Minerando correções…' : 'Analisar minhas correções'}
          </button>
        </div>

        {distilled ? (
          <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
            <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)' }}>
              Escaneadas <b>{distilled.scanned_sessions}</b> sessões · <b>{distilled.corrections_found}</b> sinais de correção · motor: <span className="mono">{fmtModelName(distilled.generated_by_model)}</span>
            </div>
            {distilled.proposals.map((p, idx) => (
              <div
                key={idx}
                className="eq-editorial-card"
                style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'flex-start', gap: 14, flexWrap: 'wrap' }}
              >
                <div style={{ flex: 1, minWidth: 240 }}>
                  <h4>
                    {p.title}{' '}
                    <span className="eq-pill gray" style={{ marginLeft: 6 }}>{p.scope}</span>
                    <span className="eq-pill blue" style={{ marginLeft: 6 }}>{p.evidence_count}x visto</span>
                  </h4>
                  <p style={{ color: 'var(--eq-ink-1)' }}>{p.rule_text}</p>
                  <p style={{ marginTop: 4, fontSize: 12 }}>{p.rationale}</p>
                </div>
                <button
                  className="eq-btn primary sm"
                  disabled={busy === `prop-${p.title}`}
                  onClick={() => handleApplyProposalAsKaizen(p)}
                >
                  <CheckCircle2 size={13} /> Aplicar como Experimento Kaizen
                </button>
              </div>
            ))}
          </div>
        ) : (
          <div className="eq-callout editorial" style={{ fontSize: 13 }}>
            Clique em <strong>Analisar minhas correções</strong> para o Equinox garimpar padrões onde você corrigiu suas IAs e gerar regras prontas com tracking PDCA.
          </div>
        )}
      </section>

      {/* 3. Local AutoResearch Shootout (Karpathy Loop on Local GPU) */}
      <section className="eq-card">
        <div className="eq-card-head">
          <div>
            <h2 className="eq-section-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
              <Trophy size={17} /> AutoResearch Local (Benchmark na sua GPU)
            </h2>
            <p className="eq-section-desc">
              Testa todos os modelos Ollama instalados em 4 desafios reais (JS, Postgres LATERAL, Vitest, JSON Audit) medindo precisão, 0 recusas, tok/s e 100% VRAM.
            </p>
          </div>
          <button className="eq-btn primary sm" disabled={busy === 'ar'} onClick={handleRunAutoResearch}>
            <Cpu size={14} /> {busy === 'ar' ? 'Testando modelos na GPU…' : 'Rodar Shootout agora'}
          </button>
        </div>

        {kaizen?.latest_autoresearch ? (
          <div>
            <div className="eq-callout good" style={{ marginBottom: 14, display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 12, flexWrap: 'wrap' }}>
              <div style={{ fontSize: 13 }}>
                <strong>{kaizen.latest_autoresearch.summary_pt}</strong>
                <div style={{ fontSize: 11.5, color: 'var(--eq-ink-2)', marginTop: 2 }}>
                  Rodado às {fmtTime(kaizen.latest_autoresearch.created_at)} ({kaizen.latest_autoresearch.trigger_source === 'idle_auto' ? 'Ocioso Auto' : 'Manual'})
                </div>
              </div>
              <button
                className="eq-btn green sm"
                disabled={busy === 'activate-winner'}
                onClick={() => handleActivateWinner(kaizen.latest_autoresearch!.winner_model)}
              >
                <CheckCircle2 size={13} /> Ativar Vencedor ({fmtModelName(kaizen.latest_autoresearch.winner_model)})
              </button>
            </div>

            <div className="eq-table-wrap">
              <table className="eq-table">
                <thead>
                  <tr>
                    <th>Modelo Local</th>
                    <th className="num">Nota Geral</th>
                    <th className="num">Precisão</th>
                    <th className="num">Sem Recusa</th>
                    <th className="num">Velocidade</th>
                    <th>VRAM</th>
                    <th>Notas</th>
                  </tr>
                </thead>
                <tbody>
                  {kaizen.latest_autoresearch.models.map((m, idx) => (
                    <tr key={m.model}>
                      <td>
                        <strong className="mono" style={{ fontSize: 12.5 }}>
                          {idx === 0 ? '★ ' : ''}
                          {fmtModelName(m.model)}
                        </strong>
                      </td>
                      <td className="num">
                        <span className={`eq-score-badge ${m.overall_score >= 75 ? 'high' : m.overall_score >= 50 ? 'mid' : 'low'}`}>
                          {Math.round(m.overall_score)}/100
                        </span>
                      </td>
                      <td className="num">{m.accuracy_pct.toFixed(0)}% ({m.tasks_passed}/{m.tasks_total})</td>
                      <td className="num">{m.zero_refusal_pct.toFixed(0)}%</td>
                      <td className="num mono">{m.est_tok_per_sec.toFixed(1)} tok/s</td>
                      <td>
                        <span className={`eq-pill ${m.vram_clean ? 'green' : 'red'}`}>
                          {m.vram_clean ? '100% VRAM' : 'Spill CPU'}
                        </span>
                      </td>
                      <td style={{ fontSize: 12, color: 'var(--eq-ink-2)' }}>{m.notes}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </div>
        ) : (
          <div className="eq-empty" style={{ padding: '16px 8px' }}>
            Nenhum shootout rodado ainda. Clique em &quot;Rodar Shootout agora&quot; (ou deixe o Analista Ocioso rodar automaticamente quando a GPU estiver livre).
          </div>
        )}
      </section>
    </div>
  );
}
