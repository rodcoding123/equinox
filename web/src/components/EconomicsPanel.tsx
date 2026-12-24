import { lazy, Suspense, useEffect, useMemo, useRef, useState } from 'react';
import {
  ArrowUpRight,
  Coins,
  Cpu,
  FolderGit2,
  SlidersHorizontal,
  Sparkles,
  X,
} from 'lucide-react';
import {
  AdaptiveDashboard,
  api,
  EconomicsReport,
  fmtMoney,
  fmtTokens,
} from '../api';
import { fetchCached, getCached, invalidateCachedPrefix, setCached } from '../cache';
import { useFocusTrap } from '../hooks/useFocusTrap';
import { useLocale } from '../i18n';
import { matchesProjectScope, ProjectScope, savedUsd } from '../selectors';
import { providerColor } from './providerColor';

const DailyCostChart = lazy(() =>
  import('./InsightCharts').then((m) => ({ default: m.DailyCostChart }))
);

interface Props {
  days: 7 | 30;
  refreshTick: number;
  adaptive?: AdaptiveDashboard | null;
  projectScope?: ProjectScope | null;
  duplicateProjectNames?: Set<string>;
  onClearProjectScope?: () => void;
  onCurrencyChange?: (next: 'USD' | 'BRL') => void;
  onOpenGateway: () => void;
  onOpenAdaptive?: () => void;
  onToast: (msg: string) => void;
}

const PLAN_PRESETS = [0, 20, 100, 200, 250];

export function EconomicsPanel({
  days,
  refreshTick,
  adaptive,
  projectScope,
  duplicateProjectNames,
  onClearProjectScope,
  onCurrencyChange,
  onOpenGateway,
  onOpenAdaptive,
  onToast,
}: Props) {
  const { t } = useLocale();
  const planModalRef = useRef<HTMLDivElement>(null);
  const [report, setReport] = useState<EconomicsReport | null>(() => getCached(`economics:${days}`));
  const [loading, setLoading] = useState(() => !getCached(`economics:${days}`));
  const [ledgerTab, setLedgerTab] = useState<'projects' | 'models'>('projects');
  const [planModalOpen, setPlanModalOpen] = useState(false);
  const [saving, setSaving] = useState(false);

  useFocusTrap(planModalRef, planModalOpen, () => setPlanModalOpen(false));

  // Plan editor state (only rendered inside modal when user clicks "Planos")
  const [claudeUsd, setClaudeUsd] = useState(200);
  const [codexUsd, setCodexUsd] = useState(200);
  const [geminiUsd, setGeminiUsd] = useState(20);
  const [usdToBrl, setUsdToBrl] = useState(5.8);
  const [kwhUsd, setKwhUsd] = useState(0.16);

  async function load(force = false) {
    const key = `economics:${days}`;
    const cached = getCached<EconomicsReport>(key);
    if (cached && !force) {
      setReport(cached);
      setLoading(false);
    }
    try {
      const rep = await fetchCached(key, () => api.economics(days), { maxAgeMs: 45_000, force });
      setReport(rep);
      const findPlan = (p: string, fallback: number) =>
        rep.providers.find((x) => x.provider === p)?.monthly_plan_usd ?? fallback;
      setClaudeUsd(findPlan('claude', 200));
      setCodexUsd(findPlan('codex', 200));
      setGeminiUsd(findPlan('gemini', 20));
      setUsdToBrl(rep.usd_to_brl || 5.8);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao carregar camada financeira.');
    } finally {
      setLoading(false);
    }
  }

  useEffect(() => {
    load(false);
  }, [days, refreshTick]);

  async function switchCurrency(next: 'USD' | 'BRL') {
    if (!report || report.currency === next) return;
    const optimistic = { ...report, currency: next };
    setReport(optimistic);
    setCached(`economics:${days}`, optimistic);
    onCurrencyChange?.(next);
    try {
      await api.economicsConfig({ currency: next });
      invalidateCachedPrefix('economics:');
    } catch {
      // keep optimistic currency
    }
  }

  async function handleSavePlans(e: React.FormEvent) {
    e.preventDefault();
    setSaving(true);
    try {
      await api.economicsConfig({
        claude_monthly_usd: Math.max(0, Number(claudeUsd) || 0),
        codex_monthly_usd: Math.max(0, Number(codexUsd) || 0),
        gemini_monthly_usd: Math.max(0, Number(geminiUsd) || 0),
        usd_to_brl: Math.max(1, Number(usdToBrl) || 5.8),
        electricity_kwh_usd: Math.max(0, Number(kwhUsd) || 0.16),
      });
      setPlanModalOpen(false);
      invalidateCachedPrefix('economics:');
      onToast(t('Valores das assinaturas atualizados.', 'Subscription amounts updated.'));
      await load(true);
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao salvar planos.', 'Failed to save plans.'));
    } finally {
      setSaving(false);
    }
  }

  async function handleOpportunityAction(kind: string) {
    if (kind === 'gateway') {
      onOpenGateway();
      return;
    }
    if (kind === 'plan') {
      setPlanModalOpen(true);
      return;
    }
    if (kind === 'terse') {
      try {
        const res = await api.setupTerseMode('direct');
        onToast(t(res.message || 'Modo Direto ativado (-35% saída).', 'Direct Mode enabled (-35% output tokens).'));
        await load();
      } catch (err) {
        onToast(err instanceof Error ? err.message : t('Erro ao ativar Modo Direto.', 'Failed to enable Direct Mode.'));
      }
      return;
    }
    onToast(t('GPU local já economiza em cada micro-fatia enviada.', 'Local GPU is already saving tokens on every micro-slice offloaded.'));
  }

  const cur = report?.currency || 'USD';
  const fx = report?.usd_to_brl || 5.8;
  // P0-01: Hoist useMemo ABOVE early returns so React 19 hook order is 100% invariant on cold load!
  const effectiveReconciled = useMemo(
    () => savedUsd(report, adaptive ?? getCached<AdaptiveDashboard>('adaptive'), days, cur, fx),
    [report, adaptive, days, cur, fx]
  );

  if (loading && !report) {
    return <div className="eq-empty">{t('Calculando valor equivalente de API e ROI das assinaturas…', 'Calculating API-equivalent value and subscription ROI…')}</div>;
  }

  if (!report) {
    return <div className="eq-empty">{t('Sem dados de custos disponíveis ainda.', 'No cost data available yet.')}</div>;
  }

  const money = (usd: number, decimals?: number) =>
    fmtMoney(usd, cur, fx, { decimals });

  const roiBadgeClass =
    report.roi_multiplier >= 1.5
      ? 'green'
      : report.roi_multiplier >= 0.85
        ? 'neutral'
        : 'amber';

  const maxProjectUsd = Math.max(0.01, ...report.projects.map((p) => p.api_equivalent_usd));
  const maxModelUsd = Math.max(0.01, ...report.models.map((m) => m.api_equivalent_usd));

  return (
    <div>
      {/* Quiet Control Strip: Currency + Plan Editor trigger (Zero exposed forms!) */}
      <div
        style={{
          display: 'flex',
          alignItems: 'center',
          justifyContent: 'space-between',
          gap: 10,
          marginBottom: 14,
          flexWrap: 'wrap',
        }}
      >
        <div style={{ fontSize: 12.5, color: 'var(--eq-ink-3)' }}>
          {cur === 'BRL'
            ? t(`Câmbio R$ ${fx.toFixed(2)}/USD · Tabela API 2026 (entrada, cache e saída)`, `FX R$ ${fx.toFixed(2)}/USD · 2026 public API rates (input, cache & output)`)
            : t('Valor equivalente em API pública 2026 (entrada, cache e saída)', '2026 public API-equivalent value (input, cache & output)')}
        </div>
        <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
          <div className="eq-seg">
            <button
              className={`eq-seg-btn ${cur === 'USD' ? 'active' : ''}`}
              onClick={() => switchCurrency('USD')}
            >
              USD
            </button>
            <button
              className={`eq-seg-btn ${cur === 'BRL' ? 'active' : ''}`}
              onClick={() => switchCurrency('BRL')}
            >
              BRL
            </button>
          </div>
          <button
            className="eq-btn soft sm"
            onClick={() => setPlanModalOpen(true)}
          >
            <SlidersHorizontal size={12} /> {t('Planos', 'Plans')}
          </button>
        </div>
      </div>

      {/* Unified 4-KPI Hairline Strip */}
      <div className="st-strip">
        <div className="st-strip-cell">
          <div className="st-cell-top">
            <span className="st-cell-name">{t(`Valor API (${days}d)`, `API value (${days}d)`)}</span>
          </div>
          <div className="st-hero-num" style={{ fontSize: 23 }}>
            {money(report.api_equivalent_usd)}
          </div>
          <div className="st-cell-foot" style={{ marginTop: 4 }}>
            <span>{t('Projeção 30d:', '30d pace:')} {money(report.projected_30d_api_usd)}</span>
          </div>
        </div>

        <div className="st-strip-cell" onClick={() => setPlanModalOpen(true)}>
          <div className="st-cell-top">
            <span className="st-cell-name">{t('Assinaturas & ROI', 'Subscriptions & ROI')}</span>
            <span className={`eq-pill ${roiBadgeClass}`}>
              {report.roi_multiplier.toFixed(1)}×
            </span>
          </div>
          <div className="st-hero-num" style={{ fontSize: 23 }}>
            {money(report.monthly_subscriptions_usd, 0)}
            <span style={{ fontSize: 12, fontWeight: 500, color: 'var(--eq-ink-3)' }}>{t('/mês', '/mo')}</span>
          </div>
          <div className="st-cell-foot" style={{ marginTop: 4 }}>
            <span>
              {report.net_value_usd >= 0
                ? t(`+${money(report.net_value_usd)} de saldo positivo`, `+${money(report.net_value_usd)} net headroom`)
                : t(`${money(report.net_value_usd)} abaixo do plano`, `${money(report.net_value_usd)} under plan`)}
            </span>
          </div>
        </div>

        <div className="st-strip-cell">
          <div className="st-cell-top" style={{ gap: 8 }}>
            <span className="st-cell-name">{t('Economia líquida Equinox', 'Net Equinox savings')}</span>
          </div>
          <div
            className="st-hero-num"
            style={{
              fontSize: 23,
              color:
                effectiveReconciled.totalSavedUsd > 0
                  ? 'var(--eq-ok)'
                  : effectiveReconciled.totalSavedUsd < 0
                    ? 'var(--eq-fail)'
                    : 'var(--eq-ink-1)',
            }}
          >
            {fmtMoney(effectiveReconciled.displayTotal, cur, 1, { decimals: 2 })}
          </div>
          <div className="st-cell-foot" style={{ marginTop: 4 }}>
            <span>
              GPU {fmtMoney(effectiveReconciled.displayLocalGross, cur, 1, { decimals: 2 })}
              {effectiveReconciled.displayShadowAndShared > 0
                ? ` · Shadow ${fmtMoney(effectiveReconciled.displayShadowAndShared, cur, 1, { decimals: 2 })}`
                : ''}{' '}
              · {t('Filtro', 'Filter')}{' '}
              {fmtMoney(effectiveReconciled.displayCliFilter, cur, 1, { decimals: 2 })}
              {effectiveReconciled.displayReviewRework > 0
                ? ` · ${t('Rev.', 'Rework')} −${fmtMoney(effectiveReconciled.displayReviewRework, cur, 1, { decimals: 2 })}`
                : ''}{' '}
              · {t('Luz', 'Power')} −{fmtMoney(effectiveReconciled.displayPower, cur, 1, { decimals: 2 })}
            </span>
          </div>
        </div>

        <div className="st-strip-cell">
          <div className="st-cell-top">
            <span className="st-cell-name">{t('Média por tarefa', 'Avg per task')}</span>
          </div>
          <div className="st-hero-num" style={{ fontSize: 23 }}>
            {money(report.cost_per_task_usd, 2)}
          </div>
          <div className="st-cell-foot" style={{ marginTop: 4 }}>
            <span>{report.total_tasks} {t('tarefas no período', 'tasks in window')}</span>
          </div>
        </div>
      </div>

      {/* Single Calm Daily Spend vs Savings Chart + Token Cost Mix */}
      <section className="st-section">
        <div className="st-panel-pad">
          <div
            style={{
              display: 'flex',
              alignItems: 'center',
              justifyContent: 'space-between',
              gap: 12,
              marginBottom: 14,
              flexWrap: 'wrap',
            }}
          >
            <div style={{ fontSize: 15, fontWeight: 600, letterSpacing: '-0.015em' }}>
              {t('Valor consumido por dia vs. economia Equinox', 'Daily API value vs. Equinox savings')}
            </div>
            <div style={{ fontSize: 12, color: 'var(--eq-ink-3)', display: 'flex', alignItems: 'center', gap: 6 }}>
              <Cpu size={12} />
              {t(`Luz GPU estimada: ${money(report.savings.local_gpu_power_usd, 2)} (já descontada)`, `Est. GPU power: ${money(report.savings.local_gpu_power_usd, 2)} (deducted)`)}
            </div>
          </div>

          <Suspense fallback={<div className="eq-empty">{t('Carregando gráfico…', 'Loading chart…')}</div>}>
            <DailyCostChart series={report.daily} currency={cur} usdToBrl={fx} />
          </Suspense>

          {/* Compact 3-segment Cost Mix Bar */}
          <div
            style={{
              marginTop: 18,
              paddingTop: 14,
              borderTop: '1px solid var(--eq-line)',
            }}
          >
            <div
              style={{
                display: 'flex',
                alignItems: 'center',
                justifyContent: 'space-between',
                gap: 8,
                fontSize: 12,
                color: 'var(--eq-ink-2)',
                marginBottom: 7,
                flexWrap: 'wrap',
              }}
            >
              <span style={{ fontWeight: 600 }}>{t('Composição do custo equivalente', 'API-equivalent cost mix')}</span>
              <div style={{ display: 'flex', gap: 14, flexWrap: 'wrap', fontVariantNumeric: 'tabular-nums' }}>
                <span>
                  <b style={{ color: '#0066ff' }}>●</b> {t('Entrada', 'Input')} {report.cost_mix.input_pct.toFixed(0)}% ({money(report.cost_mix.input_usd)})
                </span>
                <span>
                  <b style={{ color: 'var(--eq-green)' }}>●</b> Cache {report.cost_mix.cache_read_pct.toFixed(0)}% ({money(report.cost_mix.cache_read_usd)})
                </span>
                <span>
                  <b style={{ color: 'var(--eq-ink-1)' }}>●</b> {t('Saída', 'Output')} {report.cost_mix.output_pct.toFixed(0)}% ({money(report.cost_mix.output_usd)})
                </span>
              </div>
            </div>
            <div
              style={{
                display: 'flex',
                height: 7,
                borderRadius: 99,
                overflow: 'hidden',
                background: 'var(--eq-line)',
                gap: 2,
              }}
            >
              {report.cost_mix.input_pct > 0 && (
                <div style={{ width: `${report.cost_mix.input_pct}%`, background: '#0066ff' }} />
              )}
              {report.cost_mix.cache_read_pct > 0 && (
                <div style={{ width: `${report.cost_mix.cache_read_pct}%`, background: 'var(--eq-green)' }} />
              )}
              {report.cost_mix.output_pct > 0 && (
                <div style={{ width: `${report.cost_mix.output_pct}%`, background: 'var(--eq-ink-1)' }} />
              )}
            </div>
          </div>
        </div>
      </section>

      {/* Subscription ROI Advisor (Plan + Tokens Used + Cost-Benefit per Provider) */}
      <section className="st-section">
        <div className="st-section-head">
          <span className="st-section-label">{t('Planos, tokens usados & custo-benefício por provedor', 'Plans, token usage & ROI by provider')}</span>
          <div style={{ display: 'flex', gap: 6 }}>
            {onOpenAdaptive && (
              <button className="eq-btn soft sm" onClick={onOpenAdaptive}>
                {t('Relay Semanal & Adaptativo →', 'Weekly Relay & Limits →')}
              </button>
            )}
            <button className="eq-btn ghost sm" onClick={() => setPlanModalOpen(true)}>
              {t('Editar planos', 'Edit plans')}
            </button>
          </div>
        </div>

        <div className="st-panel">
          {report.providers.map((p) => {
            const pillTone =
              p.verdict === 'great_value'
                ? 'green'
                : p.verdict === 'underused'
                  ? 'amber'
                  : 'neutral';
            const tokCount = p.billable_tokens ?? 0;
            const cost1m = p.cost_per_1m_usd ?? 0;
            return (
              <div
                key={p.provider}
                className="st-row clickable"
                onClick={() => setPlanModalOpen(true)}
              >
                <div className="st-row-left">
                  <div
                    className="st-row-icon"
                    style={{ background: 'var(--eq-card)', border: '1px solid var(--eq-line)' }}
                  >
                    <span
                      style={{
                        width: 9,
                        height: 9,
                        borderRadius: '50%',
                        background: providerColor(p.provider),
                      }}
                    />
                  </div>
                  <div style={{ minWidth: 0 }}>
                    <div className="st-row-title" style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                      <span>{p.label}</span>
                      <span className="eq-pill gray" style={{ fontSize: 10.5, fontWeight: 600 }}>
                        {t('Plano', 'Plan')} {money(p.monthly_plan_usd, 0)}{t('/mês', '/mo')}
                      </span>
                      {tokCount > 0 && (
                        <span className="mono" style={{ fontSize: 11, color: 'var(--eq-ink-2)', fontWeight: 500 }}>
                          {fmtTokens(tokCount)} tok ({days}d)
                        </span>
                      )}
                      {p.top_model && (
                        <span className="mono" style={{ fontSize: 10.5, color: 'var(--eq-ink-3)', fontWeight: 400 }}>
                          · {p.top_model}
                        </span>
                      )}
                    </div>
                    <div className="st-row-sub">
                      {t(p.advice_pt, p.advice_en || p.advice_pt)}
                      {cost1m > 0 ? ` · ${t('Custo efetivo', 'Effective cost')}: ${money(cost1m, 2)}/1M tok` : ''}
                    </div>
                  </div>
                </div>
                <div className="st-row-right" style={{ gap: 12 }}>
                  <div style={{ textAlign: 'right', fontVariantNumeric: 'tabular-nums' }}>
                    <div style={{ fontSize: 13.5, fontWeight: 600 }}>
                      {money(p.projected_30d_api_usd)}
                      <span style={{ fontSize: 11, fontWeight: 400, color: 'var(--eq-ink-3)' }}> equiv./30d</span>
                    </div>
                    <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                      {p.tasks_count} {t('tarefas', 'tasks')} · {p.sessions_count} {t('sessões', 'sessions')}
                    </div>
                  </div>
                  <span className={`eq-pill ${pillTone}`} title={t('Custo-benefício: valor equivalente entregue dividido pela mensalidade', 'Value delivered divided by monthly subscription')}>
                    {p.monthly_plan_usd > 0 ? `${p.roi_multiplier.toFixed(1)}× ROI` : t('Grátis', 'Free')}
                  </span>
                </div>
              </div>
            );
          })}
        </div>
      </section>

      {/* Quantified Money-on-the-Table Opportunities (only shown if genuine savings exist) */}
      {report.opportunities.length > 0 && (
        <section className="st-section">
          <div className="st-section-head">
            <span className="st-section-label">
              {t(`Onde economizar mais · até ${money(report.potential_monthly_savings_usd)}/mês`, `Where to save more · up to ${money(report.potential_monthly_savings_usd)}/mo`)}
            </span>
          </div>

          <div className="st-panel">
            {report.opportunities.map((opp) => (
              <div key={opp.id} className="st-row">
                <div className="st-row-left">
                  <div className="st-row-icon" style={{ background: 'var(--eq-green-bg)', color: 'var(--eq-green)' }}>
                    <Sparkles size={14} />
                  </div>
                  <div style={{ minWidth: 0 }}>
                    <div className="st-row-title">{t(opp.title_pt, opp.title_en || opp.title_pt)}</div>
                    <div className="st-row-sub">{t(opp.detail_pt, opp.detail_en || opp.detail_pt)}</div>
                  </div>
                </div>
                <div className="st-row-right">
                  <span className="eq-pill green">+{money(opp.est_monthly_usd)}{t('/mês', '/mo')}</span>
                  <button
                    className="eq-btn soft sm"
                    onClick={() => handleOpportunityAction(opp.action_kind)}
                  >
                    {opp.action_kind === 'gateway'
                      ? t('Abrir Modo leve', 'Open Lean mode')
                      : opp.action_kind === 'terse'
                        ? t('Ativar', 'Enable')
                        : t('Revisar', 'Review')}
                    <ArrowUpRight size={12} />
                  </button>
                </div>
              </div>
            ))}
          </div>
        </section>
      )}

      {/* Per-Project / Per-Model Cost Ledger */}
      <section className="st-section">
        <div className="st-section-head">
          <span className="st-section-label">
            {ledgerTab === 'projects'
              ? t('Custo equivalente por projeto', 'API-equivalent cost by project')
              : t('Custo equivalente por modelo', 'API-equivalent cost by model')}
          </span>
          <div className="eq-seg">
            <button
              className={`eq-seg-btn ${ledgerTab === 'projects' ? 'active' : ''}`}
              onClick={() => setLedgerTab('projects')}
            >
              {t('Por projeto', 'By project')}
            </button>
            <button
              className={`eq-seg-btn ${ledgerTab === 'models' ? 'active' : ''}`}
              onClick={() => setLedgerTab('models')}
            >
              {t('Por modelo', 'By model')}
            </button>
          </div>
        </div>

        <div className="st-panel">
          {ledgerTab === 'projects' ? (() => {
            const scopeHasDuplicateName = Boolean(
              projectScope && duplicateProjectNames?.has(projectScope.name.trim().toLowerCase())
            );
            // P1-03: Search BOTH top-12 projects AND individual tail_projects so billed projects outside
            // top 12 still show their exact row instead of falsely reporting "No billed cost".
            const allIndividualProjects = [
              ...report.projects.filter((pr) => !pr.is_other_bucket),
              ...(report.tail_projects ?? []),
            ];
            const displayProjects = projectScope
              ? allIndividualProjects.filter((pr) =>
                  matchesProjectScope({ project: pr.project }, projectScope)
                )
              : report.projects;
            return displayProjects.length === 0 ? (
              <div className="eq-empty" style={{ padding: 24 }}>
                <div>
                  {projectScope
                    ? t(`Nenhum custo faturado registrado para ${projectScope.name} neste período.`, `No billed cost recorded for ${projectScope.name} in this window.`)
                    : t('Nenhum projeto com sessões faturadas neste período.', 'No projects with billed sessions in this window.')}
                </div>
                {projectScope && onClearProjectScope && (
                  <button
                    type="button"
                    className="eq-btn soft sm"
                    style={{ marginTop: 10 }}
                    onClick={onClearProjectScope}
                  >
                    {t('Ver todos os projetos', 'Show all projects')}
                  </button>
                )}
              </div>
            ) : (
              <>
                {scopeHasDuplicateName && projectScope && (
                  <div
                    style={{
                      padding: '8px 14px',
                      fontSize: 12,
                      color: 'var(--eq-ink-2)',
                      background: 'var(--eq-canvas)',
                      borderBottom: '1px solid var(--eq-line)',
                    }}
                  >
                    {t(
                      `Custo agrupado por nome do projeto (inclui todos os checkouts chamados "${projectScope.name}").`,
                      `Combined across checkouts named "${projectScope.name}" (billing logs aggregate by project name).`
                    )}
                  </div>
                )}
                {displayProjects.map((pr) => {
                const widthPct = Math.max(4, (pr.api_equivalent_usd / maxProjectUsd) * 100);
                const rawProj = (pr.project || '').trim();
                const isGeneral =
                  !rawProj ||
                  rawProj.toLowerCase() === 'geral' ||
                  rawProj.toLowerCase() === 'sessões gerais' ||
                  rawProj.toLowerCase() === 'sessoes gerais' ||
                  !/[\p{L}\p{N}]/u.test(rawProj);
                const projLabel = pr.is_other_bucket
                  ? t(`Outros projetos (${pr.other_count ?? ''})`, `Other projects (${pr.other_count ?? ''})`)
                  : isGeneral
                    ? t('Sessões gerais', 'General sessions')
                    : pr.project;
                return (
                  <div key={pr.project} className="st-row" style={{ alignItems: 'center' }}>
                    <div className="st-row-left" style={{ flex: 1, minWidth: 0 }}>
                      <div className="st-row-icon">
                        <FolderGit2 size={14} />
                      </div>
                      <div style={{ flex: 1, minWidth: 0 }}>
                        <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                          <span className="st-row-title">{projLabel}</span>
                          <span style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                            {pr.tasks_count} {t(pr.tasks_count === 1 ? 'tarefa' : 'tarefas', pr.tasks_count === 1 ? 'task' : 'tasks')} · {money(pr.cost_per_task_usd, 2)}{t('/tarefa', '/task')}
                          </span>
                          {pr.local_savings_usd > 0.05 && (
                            <span className="eq-pill green">
                              {t('GPU poupou', 'GPU saved')} {money(pr.local_savings_usd, 2)}
                            </span>
                          )}
                        </div>
                        <div className="st-track" style={{ marginTop: 6, maxWidth: 340 }}>
                          <div
                            className="st-track-fill"
                            style={{
                              width: `${widthPct}%`,
                              background: providerColor(pr.top_provider),
                            }}
                          />
                        </div>
                      </div>
                    </div>
                    <div className="st-row-right" style={{ fontVariantNumeric: 'tabular-nums' }}>
                      <div style={{ textAlign: 'right' }}>
                        <div style={{ fontSize: 13.5, fontWeight: 600 }}>
                          {money(pr.api_equivalent_usd)}
                        </div>
                        <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                          {pr.share_pct.toFixed(0)}% · {pr.top_provider}
                        </div>
                      </div>
                    </div>
                  </div>
                );
              })}
              </>
            );
          })() : report.models.length === 0 ? (
            <div className="eq-empty" style={{ padding: 24 }}>
              {t('Nenhum modelo medido neste período.', 'No models measured in this window.')}
            </div>
          ) : (
            report.models.slice(0, 10).map((m) => {
              const widthPct = Math.max(4, (m.api_equivalent_usd / maxModelUsd) * 100);
              return (
                <div key={`${m.provider}-${m.model}`} className="st-row" style={{ alignItems: 'center' }}>
                  <div className="st-row-left" style={{ flex: 1, minWidth: 0 }}>
                    <div
                      className="st-row-icon"
                      style={{ background: 'var(--eq-card)', border: '1px solid var(--eq-line)' }}
                      aria-hidden="true"
                    >
                      <span
                        style={{
                          width: 8,
                          height: 8,
                          borderRadius: '50%',
                          background: providerColor(m.provider),
                        }}
                      />
                    </div>
                    <div style={{ flex: 1, minWidth: 0 }}>
                      <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                        <span className="st-row-title mono" style={{ fontSize: 13 }}>{m.model}</span>
                        <span style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                          {m.tasks} {t(m.tasks === 1 ? 'tarefa' : 'tarefas', m.tasks === 1 ? 'task' : 'tasks')} · {fmtTokens(m.billable_tokens)} tok · cache {fmtTokens(m.cache_read_tokens)}
                        </span>
                      </div>
                      <div className="st-track" style={{ marginTop: 6, maxWidth: 340 }}>
                        <div
                          className="st-track-fill"
                          style={{
                            width: `${widthPct}%`,
                            background: providerColor(m.provider),
                          }}
                        />
                      </div>
                    </div>
                  </div>
                  <div className="st-row-right" style={{ fontVariantNumeric: 'tabular-nums' }}>
                    <div style={{ textAlign: 'right' }}>
                      <div style={{ fontSize: 13.5, fontWeight: 600 }}>
                        {money(m.api_equivalent_usd)}
                      </div>
                      <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                        {money(m.cost_per_task_usd, 2)}/{t('tarefa', 'task')}
                      </div>
                    </div>
                  </div>
                </div>
              );
            })
          )}
        </div>
      </section>

      {/* Clean Plan & FX Settings Modal (on-demand only!) */}
      {planModalOpen && (
        <div className="st-backdrop center" onClick={() => setPlanModalOpen(false)}>
          <div ref={planModalRef} className="st-modal" role="dialog" aria-modal="true" aria-label={t('Suas assinaturas mensais (USD)', 'Monthly subscriptions (USD)')} style={{ maxWidth: 460 }} onClick={(e) => e.stopPropagation()}>
            <div className="st-drawer-head">
              <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                <Coins size={15} />
                <h3 className="st-drawer-title">{t('Suas assinaturas mensais (USD)', 'Monthly subscriptions (USD)')}</h3>
              </div>
              <button
                className="st-icon-btn"
                aria-label={t('Fechar', 'Close')}
                onClick={() => setPlanModalOpen(false)}
              >
                <X size={14} />
              </button>
            </div>
            <form
              onSubmit={handleSavePlans}
              style={{ padding: 20, display: 'flex', flexDirection: 'column', gap: 14 }}
            >
              <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap', paddingBottom: 10, borderBottom: '1px solid var(--eq-line)' }}>
                <span style={{ fontSize: 11.5, color: 'var(--eq-ink-3)', alignSelf: 'center', marginRight: 4 }}>{t('Presets rápidos:', 'Quick presets:')}</span>
                <button
                  type="button"
                  className="eq-btn soft sm"
                  onClick={() => {
                    setClaudeUsd(20);
                    setCodexUsd(20);
                    setGeminiUsd(20);
                  }}
                >
                  Trio Smart (3×$20)
                </button>
                <button
                  type="button"
                  className="eq-btn soft sm"
                  onClick={() => {
                    setClaudeUsd(200);
                    setCodexUsd(200);
                    setGeminiUsd(200);
                  }}
                >
                  Trio Ultra (3×$200)
                </button>
              </div>
              {[
                { label: 'Claude (Pro $20 · Max $100 / $200)', value: claudeUsd, set: setClaudeUsd },
                { label: 'Codex / ChatGPT (Plus $20 · Pro $200)', value: codexUsd, set: setCodexUsd },
                { label: 'Antigravity / Google AI (Pro $20 · Ultra $200)', value: geminiUsd, set: setGeminiUsd },
              ].map((item) => (
                <div key={item.label}>
                  <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginBottom: 6 }}>
                    <label style={{ fontSize: 12.5, fontWeight: 600, color: 'var(--eq-ink)' }}>
                      {item.label}
                    </label>
                    <input
                      type="number"
                      min={0}
                      max={5000}
                      step={1}
                      className="eq-input mono"
                      style={{ width: 88, textAlign: 'right', padding: '5px 8px' }}
                      value={item.value}
                      onChange={(e) => item.set(Number(e.target.value))}
                    />
                  </div>
                  <div style={{ display: 'flex', gap: 5, flexWrap: 'wrap' }}>
                    {PLAN_PRESETS.map((p) => (
                      <button
                        key={p}
                        type="button"
                        className={`eq-btn sm ${item.value === p ? 'primary' : 'soft'}`}
                        onClick={() => item.set(p)}
                      >
                        ${p}
                      </button>
                    ))}
                  </div>
                </div>
              ))}

              <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 10, paddingTop: 6, borderTop: '1px solid var(--eq-line)' }}>
                <div>
                  <label style={{ display: 'block', fontSize: 12, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                    {t('Câmbio USD → BRL', 'USD → BRL FX rate')}
                  </label>
                  <input
                    type="number"
                    min={1}
                    max={20}
                    step={0.05}
                    className="eq-input mono"
                    value={usdToBrl}
                    onChange={(e) => setUsdToBrl(Number(e.target.value))}
                  />
                </div>
                <div>
                  <label style={{ display: 'block', fontSize: 12, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                    {t('Energia GPU (USD/kWh)', 'GPU Power (USD/kWh)')}
                  </label>
                  <input
                    type="number"
                    min={0}
                    max={2}
                    step={0.01}
                    className="eq-input mono"
                    value={kwhUsd}
                    onChange={(e) => setKwhUsd(Number(e.target.value))}
                  />
                </div>
              </div>

              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
                <button
                  type="button"
                  className="eq-btn soft"
                  onClick={() => setPlanModalOpen(false)}
                >
                  {t('Cancelar', 'Cancel')}
                </button>
                <button type="submit" className="eq-btn primary" disabled={saving}>
                  {saving ? t('Salvando…', 'Saving…') : t('Salvar planos', 'Save plans')}
                </button>
              </div>
            </form>
          </div>
        </div>
      )}
    </div>
  );
}
