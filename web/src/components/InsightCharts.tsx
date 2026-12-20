import { useState } from 'react';
import {
  DailyCostPoint,
  DailyTrendPoint,
  KaizenWeekPoint,
  ProviderContextDiet,
  QuadrantPoint,
  QuotaRadarItem,
  WaterfallTurn,
  fmtMoney,
  fmtTokens,
} from '../api';
import { useLocale } from '../i18n';
import { providerColor } from './providerColor';

export { providerColor };

export function QualityRing({
  score,
  size = 54,
  stroke = 5.5,
}: {
  score: number;
  size?: number;
  stroke?: number;
}) {
  const clamped = Math.max(0, Math.min(100, Math.round(score)));
  const r = (size - stroke) / 2;
  const circ = 2 * Math.PI * r;
  const dash = (clamped / 100) * circ;
  const color = clamped >= 75 ? '#1e8e3e' : clamped >= 50 ? '#b25900' : '#c92a2a';

  return (
    <svg width={size} height={size} viewBox={`0 0 ${size} ${size}`} aria-label={`Qualidade ${clamped}`}>
      <circle
        cx={size / 2}
        cy={size / 2}
        r={r}
        fill="none"
        stroke="var(--eq-line)"
        strokeWidth={stroke}
      />
      <circle
        cx={size / 2}
        cy={size / 2}
        r={r}
        fill="none"
        stroke={color}
        strokeWidth={stroke}
        strokeLinecap="round"
        strokeDasharray={`${dash.toFixed(1)} ${circ.toFixed(1)}`}
        transform={`rotate(-90 ${size / 2} ${size / 2})`}
      />
      <text
        x="50%"
        y="50%"
        textAnchor="middle"
        dominantBaseline="central"
        fontSize={size * 0.29}
        fontWeight="700"
        fill="var(--eq-ink-1)"
        style={{ fontVariantNumeric: 'tabular-nums' }}
      >
        {clamped}
      </text>
    </svg>
  );
}

export function QuadrantScatterChart({ points }: { points: QuadrantPoint[] }) {
  const { t } = useLocale();
  const [hoverIdx, setHoverIdx] = useState<number | null>(null);
  const w = 500;
  const h = 264;
  const padL = 44;
  const padR = 26;
  const padT = 22;
  const padB = 42;
  const plotW = w - padL - padR;
  const plotH = h - padT - padB;

  if (!points.length) {
    return <div className="eq-empty">{t('Sem dados suficientes ainda para o gráfico de eficiência.', 'Not enough data yet for the efficiency chart.')}</div>;
  }

  const maxTok = Math.max(
    10_000,
    ...points.map((p) => p.avg_tokens_per_task * 1.15)
  );
  const maxTasks = Math.max(1, ...points.map((p) => p.tasks_count));

  const xPos = (tok: number) => {
    const ratio = Math.log10(Math.max(500, tok) / 500) / Math.log10(Math.max(10_000, maxTok) / 500);
    return padL + Math.max(0, Math.min(1, ratio)) * plotW;
  };
  const yPos = (q: number) => padT + (1 - Math.max(0, Math.min(100, q)) / 100) * plotH;

  const idealXEnd = padL + plotW * 0.48;
  const idealYBottom = yPos(70);

  const friendlyPointName = (pt: typeof points[number]) => {
    const idLow = pt.id.toLowerCase();
    const lblLow = pt.label.toLowerCase();
    if (idLow === 'peer:gemini' || lblLow.includes('antigravity') || lblLow === 'peer:gemini') {
      return 'Antigravity';
    }
    if (idLow === 'peer:codex' || lblLow === 'peer:codex') {
      return pt.kind === 'local' ? 'Codex (peer)' : 'Codex';
    }
    if (idLow === 'peer:claude' || lblLow === 'peer:claude') {
      return pt.kind === 'local' ? 'Claude (peer)' : 'Claude';
    }
    const cleaned = pt.label
      .replace(/^local:[^:]+:/i, '')
      .replace(/^hf:[^/]+\//i, '')
      .replace(/-GSQ-RCO.*$/i, '')
      .replace(/-GGUF.*$/i, '')
      .replace(/-/g, ' ');
    return cleaned.length > 15 ? `${cleaned.slice(0, 14)}…` : cleaned;
  };

  const hovered = hoverIdx !== null ? points[hoverIdx] : null;
  const hoverX = hovered ? (xPos(hovered.avg_tokens_per_task) / w) * 100 : 0;
  const hoverY = hovered ? (yPos(hovered.quality_score) / h) * 100 : 0;

  return (
    <div className="eq-chart-wrap">
      {hovered && (
        <div
          className="eq-chart-tooltip"
          style={{ left: `${Math.min(82, Math.max(18, hoverX))}%`, top: `${Math.max(16, hoverY)}%` }}
        >
          <div style={{ fontWeight: 600 }}>{friendlyPointName(hovered)}</div>
          <div>
            {t('Qualidade:', 'Quality:')} <b>{Math.round(hovered.quality_score)}/100</b> · {t('Média:', 'Avg:')}{' '}
            <b>{fmtTokens(hovered.avg_tokens_per_task)} {t('tok/tarefa', 'tok/task')}</b>
          </div>
          <div style={{ opacity: 0.78 }}>
            {hovered.tasks_count} {hovered.kind === 'local' ? 'Work Orders' : t('tarefas reais', 'real tasks')}
          </div>
        </div>
      )}

      <svg
        viewBox={`0 0 ${w} ${h}`}
        style={{ width: '100%', height: 'auto', display: 'block' }}
        role="img"
        aria-label="Matriz Qualidade por Tokens por Tarefa"
      >
        {/* Emerald Ideal Zone (Top-Left: High Quality, Low Tokens) */}
        <rect
          x={padL}
          y={padT}
          width={idealXEnd - padL}
          height={idealYBottom - padT}
          rx={8}
          fill="rgba(30, 142, 62, 0.065)"
        />
        <text x={padL + 8} y={padT + 14} fontSize={10} fontWeight="600" fill="#1e8e3e">
          {t('Zona Ideal (alta qualidade · baixo custo)', 'Ideal Zone (high quality · low cost)')}
        </text>

        {/* Horizontal gridlines */}
        {[0, 25, 50, 75, 100].map((v) => {
          const y = yPos(v);
          return (
            <g key={v}>
              <line
                x1={padL}
                y1={y}
                x2={w - padR}
                y2={y}
                stroke="var(--eq-line)"
                strokeDasharray={v === 0 ? undefined : '3 3'}
              />
              <text x={padL - 8} y={y + 3.5} textAnchor="end" fontSize={10} fill="var(--eq-ink-3)">
                {v}
              </text>
            </g>
          );
        })}

        {/* Vertical axis ticks (log scale landmarks) */}
        {[1000, 5000, 25000, 100000, 500000]
          .filter((t) => t <= maxTok * 1.1)
          .map((t) => {
            const x = xPos(t);
            return (
              <g key={t}>
                <line
                  x1={x}
                  y1={padT}
                  x2={x}
                  y2={padT + plotH}
                  stroke="var(--eq-line)"
                  strokeDasharray="2 3"
                />
                <text x={x} y={h - 18} textAnchor="middle" fontSize={10} fill="var(--eq-ink-3)">
                  {fmtTokens(t)}
                </text>
              </g>
            );
          })}

        <text
          x={padL + plotW / 2}
          y={h - 3}
          textAnchor="middle"
          fontSize={10}
          fill="var(--eq-ink-3)"
          fontWeight="500"
        >
          {t('Tokens médios por tarefa (escala log → menor é mais econômico)', 'Average tokens per task (log scale → lower is more efficient)')}
        </text>

        {/* Points with collision-free labels */}
        {(() => {
          const dots = points.map((pt, origIdx) => {
            const cx = xPos(pt.avg_tokens_per_task);
            const cy = yPos(pt.quality_score);
            const radius = 6.5 + Math.sqrt(pt.tasks_count / maxTasks) * 9.5;
            return { pt, origIdx, cx, cy, radius };
          });
          // Reserve Ideal Zone caption box so no dot label ever overlaps it.
          const placedLabels: { x1: number; y1: number; x2: number; y2: number }[] = [
            { x1: padL + 2, y1: padT + 2, x2: padL + 220, y2: padT + 22 },
          ];
          const overlaps = (b: { x1: number; y1: number; x2: number; y2: number }, selfIdx: number) => {
            if (b.x1 < padL || b.x2 > padL + plotW || b.y1 < padT || b.y2 > padT + plotH) return true;
            for (const p of placedLabels) {
              if (b.x1 < p.x2 + 4 && b.x2 > p.x1 - 4 && b.y1 < p.y2 + 2 && b.y2 > p.y1 - 2) return true;
            }
            for (let j = 0; j < dots.length; j++) {
              if (j === selfIdx) continue;
              const d = dots[j];
              const pad = d.radius + 4;
              if (b.x1 < d.cx + pad && b.x2 > d.cx - pad && b.y1 < d.cy + pad && b.y2 > d.cy - pad) return true;
            }
            return false;
          };
          // Prioritize frontier provider dots (Antigravity, Claude, Codex) FIRST so they always keep labels.
          const order = dots
            .map((_, idx) => idx)
            .sort((a, b) => {
              const aFront = dots[a].pt.kind !== 'local' ? 0 : 1;
              const bFront = dots[b].pt.kind !== 'local' ? 0 : 1;
              if (aFront !== bFront) return aFront - bFront;
              return dots[b].pt.tasks_count - dots[a].pt.tasks_count;
            });
          const chosenByIdx = new Map<number, { x: number; y: number; anchor: 'middle' | 'start' | 'end' }>();
          for (const i of order) {
            const { pt, cx, cy, radius } = dots[i];
            const shortLabel = friendlyPointName(pt);
            const w = Math.max(36, shortLabel.length * 6.0);
            const h = 12;
            const candidates: Array<{ x: number; y: number; anchor: 'middle' | 'start' | 'end' }> = [
              { x: cx, y: cy - radius - 6, anchor: 'middle' },
              { x: cx - radius - 6, y: cy + 4, anchor: 'end' },
              { x: cx, y: cy + radius + 13, anchor: 'middle' },
              { x: cx + radius + 6, y: cy + 4, anchor: 'start' },
              { x: cx - radius - 6, y: cy - 6, anchor: 'end' },
              { x: cx - radius - 6, y: cy + 16, anchor: 'end' },
              { x: cx, y: cy - radius - 20, anchor: 'middle' },
              { x: cx, y: cy + radius + 27, anchor: 'middle' },
            ];
            for (const c of candidates) {
              const x1 = c.anchor === 'middle' ? c.x - w / 2 : c.anchor === 'end' ? c.x - w : c.x;
              const box = { x1, y1: c.y - h + 2, x2: x1 + w, y2: c.y + 2 };
              if (!overlaps(box, i)) {
                chosenByIdx.set(i, c);
                placedLabels.push(box);
                break;
              }
            }
          }
          return dots.map(({ pt, cx, cy, radius }, i) => {
            const color = providerColor(pt.provider, pt.kind);
            const isHovered = hoverIdx === i;
            const shortLabel = friendlyPointName(pt);
            const chosen = chosenByIdx.get(i) ?? null;
            return (
              <g
                key={pt.id}
                style={{ cursor: 'pointer' }}
                onMouseEnter={() => setHoverIdx(i)}
                onMouseLeave={() => setHoverIdx(null)}
              >
                {isHovered && (
                  <circle cx={cx} cy={cy} r={radius + 5} fill={color} fillOpacity={0.14} />
                )}
                <circle
                  cx={cx}
                  cy={cy}
                  r={radius}
                  fill={color}
                  fillOpacity={pt.kind === 'local' ? 0.85 : 0.8}
                  stroke="var(--eq-card)"
                  strokeWidth={2}
                />
                {(chosen || isHovered) && (
                  <text
                    x={chosen ? chosen.x : cx}
                    y={chosen ? chosen.y : cy - radius - 6}
                    textAnchor={chosen ? chosen.anchor : 'middle'}
                    fontSize={10.5}
                    fontWeight="600"
                    fill="var(--eq-ink-1)"
                    paintOrder="stroke"
                    stroke="var(--eq-card)"
                    strokeWidth={3}
                  >
                    {shortLabel}
                  </text>
                )}
              </g>
            );
          });
        })()}
      </svg>

      <div className="eq-legend-row">
        <span className="eq-legend-item">
          <span className="eq-legend-swatch" style={{ background: '#c25e2c' }} /> Claude
        </span>
        <span className="eq-legend-item">
          <span className="eq-legend-swatch" style={{ background: 'var(--eq-ink-1)' }} /> Codex
        </span>
        <span className="eq-legend-item">
          <span className="eq-legend-swatch" style={{ background: '#0071e3' }} /> Antigravity
        </span>
        <span className="eq-legend-item">
          <span className="eq-legend-swatch" style={{ background: '#1e8e3e' }} /> {t('GPU Local (grátis)', 'Local GPU (free)')}
        </span>
      </div>
    </div>
  );
}

export function DailyTrendChart({ series }: { series: DailyTrendPoint[] }) {
  const { t } = useLocale();
  const [hoverIdx, setHoverIdx] = useState<number | null>(null);
  const w = 500;
  const h = 230;
  const padL = 46;
  const padR = 14;
  const padT = 18;
  const padB = 30;
  const plotW = w - padL - padR;
  const plotH = h - padT - padB;

  if (!series.length) {
    return <div className="eq-empty">{t('Sem série diária registrada neste período.', 'No daily series recorded in this window.')}</div>;
  }

  const maxDay = Math.max(
    10_000,
    ...series.map((d) =>
      Math.max(d.claude_tokens + d.codex_tokens + d.gemini_tokens, d.saved_tokens)
    )
  );
  const barStep = plotW / Math.max(series.length, 1);
  const barW = Math.min(28, Math.max(8, barStep * 0.56));
  const yScale = (v: number) => (v / maxDay) * plotH;

  const hovered = hoverIdx !== null ? series[hoverIdx] : null;
  const hoverPctX =
    hoverIdx !== null ? ((padL + hoverIdx * barStep + barStep / 2) / w) * 100 : 50;

  return (
    <div className="eq-chart-wrap">
      {hovered && (
        <div
          className="eq-chart-tooltip"
          style={{ left: `${Math.min(82, Math.max(18, hoverPctX))}%`, top: '16%' }}
        >
          <div style={{ fontWeight: 600 }}>{hovered.day}</div>
          <div>
            {t('Assinaturas:', 'Subscriptions:')}{' '}
            <b>
              {fmtTokens(hovered.claude_tokens + hovered.codex_tokens + hovered.gemini_tokens)}
            </b>{' '}
            · {t('Poupados:', 'Saved:')} <b style={{ color: '#6ee7b7' }}>{fmtTokens(hovered.saved_tokens)}</b>
          </div>
          <div style={{ opacity: 0.78 }}>
            {hovered.tasks_count} {t('tarefas', 'tasks')} · {hovered.work_orders} WOs · {t('Qualidade', 'Quality')}{' '}
            {Math.round(hovered.avg_quality)}
          </div>
        </div>
      )}

      <svg
        viewBox={`0 0 ${w} ${h}`}
        style={{ width: '100%', height: 'auto', display: 'block' }}
        role="img"
        aria-label={t('Consumo diário por provedor e economia local', 'Daily burn by provider and local GPU savings')}
      >
        {[0, 0.5, 1].map((frac) => {
          const y = padT + (1 - frac) * plotH;
          return (
            <g key={frac}>
              <line
                x1={padL}
                y1={y}
                x2={w - padR}
                y2={y}
                stroke="var(--eq-line)"
                strokeDasharray={frac === 0 ? undefined : '3 3'}
              />
              <text x={padL - 8} y={y + 3.5} textAnchor="end" fontSize={10} fill="var(--eq-ink-3)">
                {fmtTokens(Math.round(maxDay * frac))}
              </text>
            </g>
          );
        })}

        {series.map((d, i) => {
          const xCenter = padL + i * barStep + barStep / 2;
          const x = xCenter - barW / 2;
          const hClaude = yScale(d.claude_tokens);
          const hCodex = yScale(d.codex_tokens);
          const hGemini = yScale(d.gemini_tokens);
          const hSaved = yScale(d.saved_tokens);

          const base = padT + plotH;
          const yClaude = base - hClaude;
          const yCodex = yClaude - hCodex;
          const yGemini = yCodex - hGemini;
          const labelStep = series.length > 14 ? 4 : series.length > 8 ? 2 : 1;

          return (
            <g
              key={d.day}
              style={{ cursor: 'pointer' }}
              onMouseEnter={() => setHoverIdx(i)}
              onMouseLeave={() => setHoverIdx(null)}
            >
              <rect
                x={padL + i * barStep}
                y={padT}
                width={barStep}
                height={plotH}
                fill={hoverIdx === i ? 'var(--eq-subtle)' : 'transparent'}
              />
              {hClaude > 0.5 && (
                <rect x={x} y={yClaude} width={barW} height={hClaude} rx={2} fill="#c25e2c" />
              )}
              {hCodex > 0.5 && (
                <rect x={x} y={yCodex} width={barW} height={hCodex} rx={2} fill="var(--eq-ink-1)" />
              )}
              {hGemini > 0.5 && (
                <rect x={x} y={yGemini} width={barW} height={hGemini} rx={2} fill="#0071e3" />
              )}
              {hSaved > 1 && (
                <rect
                  x={x + barW + 2}
                  y={base - hSaved}
                  width={Math.max(4, barW * 0.3)}
                  height={hSaved}
                  rx={2}
                  fill="#1e8e3e"
                />
              )}
              {i % labelStep === 0 && (
                <text x={xCenter} y={h - 8} textAnchor="middle" fontSize={9.5} fill="var(--eq-ink-3)">
                  {d.day.slice(5)}
                </text>
              )}
            </g>
          );
        })}
      </svg>

      <div className="eq-legend-row">
        <span className="eq-legend-item">
          <span className="eq-legend-swatch" style={{ background: '#c25e2c' }} /> Claude
        </span>
        <span className="eq-legend-item">
          <span className="eq-legend-swatch" style={{ background: 'var(--eq-ink-1)' }} /> Codex
        </span>
        <span className="eq-legend-item">
          <span className="eq-legend-swatch" style={{ background: '#0071e3' }} /> Antigravity
        </span>
        <span className="eq-legend-item">
          <span className="eq-legend-swatch" style={{ background: '#1e8e3e' }} /> {t('Poupados (GPU local)', 'Saved (local GPU)')}
        </span>
      </div>
    </div>
  );
}

export function Turn0DietBars({ providers }: { providers: ProviderContextDiet[] }) {
  const { t } = useLocale();
  const maxTurn0 = Math.max(10_000, ...providers.map((p) => p.total_turn0_tokens));

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
      {providers.map((p) => {
        const mcpPct = Math.min(100, (p.estimated_mcp_tokens / maxTurn0) * 100);
        const rulesPct = Math.min(100 - mcpPct, (p.rules_tokens / maxTurn0) * 100);
        const pillClass =
          p.status === 'bloated' ? 'red' : p.status === 'moderate' ? 'amber' : 'green';
        const pillLabel =
          p.status === 'bloated'
            ? t('Pesado', 'Heavy')
            : p.status === 'moderate'
              ? t('Moderado', 'Moderate')
              : t('Enxuto', 'Lean');

        return (
          <div
            key={p.provider}
            style={{
              background: 'var(--eq-subtle)',
              borderRadius: 'var(--eq-r-md)',
              padding: '13px 15px',
              border: '1px solid var(--eq-line)',
            }}
          >
            <div
              style={{
                display: 'flex',
                alignItems: 'center',
                justifyContent: 'space-between',
                gap: 10,
                marginBottom: 8,
                flexWrap: 'wrap',
              }}
            >
              <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                <strong style={{ fontSize: 14 }}>{p.label}</strong>
                <span className={`eq-pill ${pillClass}`}>{pillLabel}</span>
              </div>
              <div className="mono" style={{ fontSize: 12.5, color: 'var(--eq-ink-2)' }}>
                <b>~{fmtTokens(p.total_turn0_tokens)}</b> {t('tok no Turno 0', 'tok on Turn 0')} ({p.mcp_count} MCPs ·{' '}
                {p.rules_words} {t('palavras de regras', 'rule words')})
              </div>
            </div>

            <div
              style={{
                height: 9,
                borderRadius: 999,
                background: 'var(--eq-line)',
                overflow: 'hidden',
                display: 'flex',
              }}
            >
              <div
                style={{
                  width: `${mcpPct}%`,
                  background: p.status === 'bloated' ? '#c92a2a' : '#0071e3',
                  height: '100%',
                }}
                title={`${t('Schemas MCP:', 'MCP Schemas:')} ~${fmtTokens(p.estimated_mcp_tokens)} tokens`}
              />
              <div
                style={{
                  width: `${rulesPct}%`,
                  background: '#f59e0b',
                  height: '100%',
                }}
                title={`${t('Regras', 'Rules')} (${p.rules_file}): ~${fmtTokens(p.rules_tokens)} tokens`}
              />
            </div>

            {p.mcp_names.length > 0 && (
              <div style={{ marginTop: 8, fontSize: 12, color: 'var(--eq-ink-3)' }}>
                {t('MCPs ativos', 'Active MCPs')} ({p.mcp_count}):{' '}
                <span className="mono">
                  {p.mcp_names.slice(0, 8).join(', ')}
                  {p.mcp_names.length > 8 ? ` +${p.mcp_names.length - 8} ${t('mais', 'more')}` : ''}
                </span>
              </div>
            )}
            {p.notes.length > 0 && (
              <div style={{ marginTop: 4, fontSize: 12, color: 'var(--eq-ink-2)' }}>
                {p.notes[0]}
              </div>
            )}
          </div>
        );
      })}
    </div>
  );
}

export function QuotaEtaBars({ items }: { items: QuotaRadarItem[] }) {
  const { t } = useLocale();
  return (
    <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fit, minmax(230px, 1fr))', gap: 12 }}>
      {items.map((item) => {
        const barColor =
          item.status === 'critical'
            ? '#c92a2a'
            : item.status === 'hot'
              ? '#b25900'
              : item.status === 'warm'
                ? '#0071e3'
                : '#1e8e3e';
        const pillCls =
          item.status === 'critical'
            ? 'red'
            : item.status === 'hot'
              ? 'amber'
              : item.status === 'warm'
                ? 'blue'
                : 'green';
        const etaText =
          item.eta_minutes_to_limit === null
            ? t('Ritmo leve', 'Light pace')
            : item.eta_minutes_to_limit === 0
              ? t('No limite!', 'At limit!')
              : item.eta_minutes_to_limit >= 60
                ? `ETA ~${Math.floor(item.eta_minutes_to_limit / 60)}h${String(item.eta_minutes_to_limit % 60).padStart(2, '0')}`
                : `ETA ~${item.eta_minutes_to_limit} min`;

        return (
          <div
            key={item.provider}
            style={{
              background: 'var(--eq-subtle)',
              borderRadius: 'var(--eq-r-md)',
              padding: '13px 15px',
              border: '1px solid var(--eq-line)',
            }}
          >
            <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginBottom: 6 }}>
              <strong style={{ fontSize: 13.5 }}>{item.label}</strong>
              <span className={`eq-pill ${pillCls}`} style={{ padding: '2px 8px', fontSize: 11.5 }}>
                {item.usage_pct.toFixed(0)}% · {etaText}
              </span>
            </div>
            <div style={{ height: 8, borderRadius: 999, background: 'var(--eq-line)', overflow: 'hidden', marginBottom: 7 }}>
              <div
                style={{
                  width: `${Math.min(100, Math.max(2, item.usage_pct))}%`,
                  height: '100%',
                  background: barColor,
                  borderRadius: 999,
                }}
              />
            </div>
            <div className="mono" style={{ fontSize: 11.5, color: 'var(--eq-ink-2)' }}>
              {fmtTokens(item.five_hour_tokens)} / {fmtTokens(item.five_hour_cap)} · {fmtTokens(item.burn_rate_per_hour)}/h
            </div>
            {item.recommended_switch && (
              <div style={{ fontSize: 11.5, color: 'var(--eq-amber)', marginTop: 4, fontWeight: 500 }}>
                {t('Sugestão: desviar próximas tarefas para', 'Suggestion: route next tasks to')} {item.recommended_switch}
              </div>
            )}
          </div>
        );
      })}
    </div>
  );
}

export function SessionWaterfallChart({ turns }: { turns: WaterfallTurn[] }) {
  const { t } = useLocale();
  const [hoverIdx, setHoverIdx] = useState<number | null>(null);
  if (!turns.length) {
    return <div className="eq-empty" style={{ padding: 16 }}>{t('Sem eventos de turno disponíveis para esta sessão.', 'No turn events available for this session.')}</div>;
  }

  const w = 540;
  const h = 190;
  const padL = 48;
  const padR = 14;
  const padT = 16;
  const padB = 26;
  const plotW = w - padL - padR;
  const plotH = h - padT - padB;
  const maxCtx = Math.max(120_000, ...turns.map((t) => t.cumulative_context));
  const step = plotW / Math.max(turns.length, 1);
  const bw = Math.min(20, Math.max(4, step * 0.65));
  const hovered = hoverIdx !== null ? turns[hoverIdx] : null;
  const hoverX = hoverIdx !== null ? ((padL + hoverIdx * step + step / 2) / w) * 100 : 50;

  return (
    <div className="eq-chart-wrap">
      {hovered && (
        <div
          className="eq-chart-tooltip"
          style={{ left: `${Math.min(82, Math.max(18, hoverX))}%`, top: '14%' }}
        >
          <div style={{ fontWeight: 600 }}>{hovered.label}</div>
          <div>
            {t('Contexto:', 'Context:')} <b>{fmtTokens(hovered.cumulative_context)}</b> ({t('salto', 'jump')} +{fmtTokens(hovered.delta_tokens)})
          </div>
          {hovered.had_error && <div style={{ color: 'var(--eq-red)' }}>{t('Teve erro de ferramenta neste turno', 'Tool error occurred on this turn')}</div>}
        </div>
      )}
      <svg viewBox={`0 0 ${w} ${h}`} style={{ width: '100%', height: 'auto', display: 'block' }}>
        {(() => {
          const y120 = padT + (1 - 120_000 / maxCtx) * plotH;
          return (
            <g>
              <line x1={padL} y1={y120} x2={w - padR} y2={y120} stroke="var(--eq-red)" strokeDasharray="4 3" strokeOpacity={0.65} />
              <rect x={w - padR - 126} y={y120 - 15} width={126} height={14} rx={4} fill="var(--eq-card)" fillOpacity={0.94} />
              <text x={w - padR - 4} y={y120 - 4} textAnchor="end" fontSize={9.5} fill="var(--eq-red)" fontWeight="600">
                {t('120k (limite saudável)', '120k (healthy limit)')}
              </text>
            </g>
          );
        })()}
        {[0, 0.5, 1].map((frac) => {
          const y = padT + (1 - frac) * plotH;
          return (
            <g key={frac}>
              <line x1={padL} y1={y} x2={w - padR} y2={y} stroke="var(--eq-line)" />
              <text x={padL - 6} y={y + 3} textAnchor="end" fontSize={9.5} fill="var(--eq-ink-3)">
                {fmtTokens(Math.round(maxCtx * frac))}
              </text>
            </g>
          );
        })}
        {turns.map((t, i) => {
          const barH = Math.max(2, (t.cumulative_context / maxCtx) * plotH);
          const x = padL + i * step + (step - bw) / 2;
          const y = padT + plotH - barH;
          const fill = t.is_spike ? 'var(--eq-red)' : t.cumulative_context >= 120_000 ? 'var(--eq-amber)' : 'var(--eq-blue)';
          return (
            <g
              key={t.turn_no}
              style={{ cursor: 'pointer' }}
              onMouseEnter={() => setHoverIdx(i)}
              onMouseLeave={() => setHoverIdx(null)}
            >
              <rect x={x} y={y} width={bw} height={barH} rx={2.5} fill={fill} fillOpacity={hoverIdx === i ? 1 : 0.82} />
              {t.had_error && <circle cx={x + bw / 2} cy={Math.max(padT + 4, y - 5)} r={3} fill="var(--eq-red)" />}
            </g>
          );
        })}
        <text x={padL + plotW / 2} y={h - 5} textAnchor="middle" fontSize={9.5} fill="var(--eq-ink-3)">
          {t('Evolução do contexto por turno (barra vermelha = maior salto de tokens)', 'Context growth per turn (red bar = largest token jump)')}
        </text>
      </svg>
    </div>
  );
}

export function KaizenWeeklyChart({ weeks }: { weeks: KaizenWeekPoint[] }) {
  const { t } = useLocale();
  if (!weeks.length) {
    return <div className="eq-empty" style={{ padding: 14 }}>{t('Coletando histórico semanal Kaizen…', 'Collecting weekly Kaizen history…')}</div>;
  }
  const w = 480;
  const h = 175;
  const padL = 46;
  const padR = 20;
  const padT = 18;
  const padB = 28;
  const plotW = w - padL - padR;
  const plotH = h - padT - padB;
  const maxTok = Math.max(20_000, ...weeks.map((wk) => wk.avg_tokens_per_task));
  const step = plotW / Math.max(weeks.length, 1);
  const bw = Math.min(44, step * 0.45);

  return (
    <svg viewBox={`0 0 ${w} ${h}`} style={{ width: '100%', height: 'auto', display: 'block' }}>
      {[0, 0.5, 1].map((frac) => {
        const y = padT + (1 - frac) * plotH;
        return (
          <g key={frac}>
            <line x1={padL} y1={y} x2={w - padR} y2={y} stroke="var(--eq-line)" strokeDasharray="3 3" />
            <text x={padL - 8} y={y + 3} textAnchor="end" fontSize={9.5} fill="var(--eq-ink-3)">
              {fmtTokens(Math.round(maxTok * frac))}
            </text>
          </g>
        );
      })}
      {weeks.map((wk, i) => {
        const cx = padL + i * step + step / 2;
        const bh = Math.max(4, (wk.avg_tokens_per_task / maxTok) * plotH);
        const y = padT + plotH - bh;
        const isLatest = i === weeks.length - 1;
        return (
          <g key={wk.week_label}>
            <rect
              x={cx - bw / 2}
              y={y}
              width={bw}
              height={bh}
              rx={5}
              fill={isLatest ? '#1e8e3e' : '#0071e3'}
              fillOpacity={isLatest ? 0.9 : 0.72}
            />
            <text x={cx} y={y - 5} textAnchor="middle" fontSize={10} fontWeight="600" fill="var(--eq-ink-1)">
              {fmtTokens(wk.avg_tokens_per_task)} · Q{Math.round(wk.avg_quality)}
            </text>
            <text x={cx} y={h - 8} textAnchor="middle" fontSize={10} fill="var(--eq-ink-2)">
              {t(
                wk.week_label,
                wk.week_label === 'Esta semana'
                  ? 'This week'
                  : wk.week_label.replace(/^Sem\s*/, 'Wk ')
              )}
            </text>
          </g>
        );
      })}
    </svg>
  );
}

export function DailyCostChart({
  series,
  currency,
  usdToBrl,
}: {
  series: DailyCostPoint[];
  currency: string;
  usdToBrl: number;
}) {
  const { t } = useLocale();
  const [hoverIdx, setHoverIdx] = useState<number | null>(null);
  const w = 520;
  const h = 216;
  const padL = 54;
  const padR = 16;
  const padT = 18;
  const padB = 30;
  const plotW = w - padL - padR;
  const plotH = h - padT - padB;

  if (!series.length) {
    return <div className="eq-empty">{t('Sem custos registrados neste período.', 'No costs recorded in this window.')}</div>;
  }

  const maxDay = Math.max(
    1,
    ...series.map((d) => Math.max(d.total_usd, d.saved_usd))
  );
  const barStep = plotW / Math.max(series.length, 1);
  const barW = Math.min(26, Math.max(7, barStep * 0.56));
  const yScale = (v: number) => (v / maxDay) * plotH;

  const hovered = hoverIdx !== null ? series[hoverIdx] : null;
  const hoverPctX =
    hoverIdx !== null ? ((padL + hoverIdx * barStep + barStep / 2) / w) * 100 : 50;

  const savedPoints = series
    .map((d, i) => {
      const cx = padL + i * barStep + barStep / 2;
      const cy = padT + plotH - yScale(d.saved_usd);
      return `${cx.toFixed(1)},${cy.toFixed(1)}`;
    })
    .join(' ');

  const labelStep = series.length > 14 ? Math.ceil(series.length / 7) : series.length > 8 ? 2 : 1;

  return (
    <div className="eq-chart-wrap">
      {hovered && (
        <div
          className="eq-chart-tooltip"
          style={{ left: `${Math.min(80, Math.max(20, hoverPctX))}%`, top: '12%' }}
        >
          <div style={{ fontWeight: 600, marginBottom: 2 }}>{hovered.label}</div>
          <div>
            {t('Valor API:', 'API Value:')} <b>{fmtMoney(hovered.total_usd, currency, usdToBrl, { decimals: 2 })}</b>
          </div>
          <div style={{ opacity: 0.82 }}>
            Claude {fmtMoney(hovered.claude_usd, currency, usdToBrl, { decimals: 2 })} · Codex{' '}
            {fmtMoney(hovered.codex_usd, currency, usdToBrl, { decimals: 2 })} · Gemini{' '}
            {fmtMoney(hovered.gemini_usd, currency, usdToBrl, { decimals: 2 })}
          </div>
          {hovered.saved_usd > 0.005 && (
            <div style={{ color: '#6ee7b7', marginTop: 2 }}>
              {t('Poupado (Equinox):', 'Saved (Equinox):')} {fmtMoney(hovered.saved_usd, currency, usdToBrl, { decimals: 2 })}
            </div>
          )}
        </div>
      )}

      <svg
        viewBox={`0 0 ${w} ${h}`}
        style={{ width: '100%', height: 'auto', display: 'block' }}
        role="img"
        aria-label={t('Custo diário equivalente em API por assinatura versus economia Equinox', 'Daily API-equivalent cost by subscription versus Equinox savings')}
      >
        {[0, 0.5, 1].map((frac) => {
          const y = padT + (1 - frac) * plotH;
          return (
            <g key={frac}>
              <line
                x1={padL}
                y1={y}
                x2={w - padR}
                y2={y}
                stroke="var(--eq-line)"
                strokeDasharray={frac === 0 ? undefined : '3 3'}
              />
              <text x={padL - 8} y={y + 3} textAnchor="end" fontSize={9.5} fill="var(--eq-ink-3)">
                {fmtMoney(maxDay * frac, currency, usdToBrl, { compact: true, decimals: frac === 0 ? 0 : 1 })}
              </text>
            </g>
          );
        })}

        {series.map((d, i) => {
          const cx = padL + i * barStep + barStep / 2;
          const x = cx - barW / 2;
          const hClaude = yScale(d.claude_usd);
          const hCodex = yScale(d.codex_usd);
          const hGemini = yScale(d.gemini_usd);
          const base = padT + plotH;
          const yClaude = base - hClaude;
          const yCodex = yClaude - hCodex;
          const yGemini = yCodex - hGemini;
          const isHov = hoverIdx === i;

          return (
            <g
              key={d.day}
              style={{ cursor: 'pointer' }}
              onMouseEnter={() => setHoverIdx(i)}
              onMouseLeave={() => setHoverIdx(null)}
            >
              {isHov && (
                <rect
                  x={x - 3}
                  y={padT}
                  width={barW + 6}
                  height={plotH}
                  rx={4}
                  fill="rgba(0, 102, 255, 0.05)"
                />
              )}
              {hClaude > 0.4 && (
                <rect x={x} y={yClaude} width={barW} height={hClaude} rx={2} fill="#c25e2c" fillOpacity={0.88} />
              )}
              {hCodex > 0.4 && (
                <rect x={x} y={yCodex} width={barW} height={hCodex} rx={2} fill="var(--eq-ink-1)" fillOpacity={0.86} />
              )}
              {hGemini > 0.4 && (
                <rect x={x} y={yGemini} width={barW} height={hGemini} rx={2} fill="#0066ff" fillOpacity={0.85} />
              )}
              {i % labelStep === 0 && (
                <text x={cx} y={h - 9} textAnchor="middle" fontSize={9.5} fill="var(--eq-ink-3)">
                  {d.label}
                </text>
              )}
            </g>
          );
        })}

        {series.some((d) => d.saved_usd > 0.01) && (
          <>
            <polyline
              fill="none"
              stroke="var(--eq-green)"
              strokeWidth={2}
              strokeLinecap="round"
              strokeLinejoin="round"
              points={savedPoints}
            />
            {series.map((d, i) => {
              if (d.saved_usd <= 0.01) return null;
              const cx = padL + i * barStep + barStep / 2;
              const cy = padT + plotH - yScale(d.saved_usd);
              return (
                <circle
                  key={`sv-${d.day}`}
                  cx={cx}
                  cy={cy}
                  r={hoverIdx === i ? 4 : 2.6}
                  fill="var(--eq-green)"
                  stroke="var(--eq-card)"
                  strokeWidth={1.3}
                />
              );
            })}
          </>
        )}
      </svg>

      <div className="eq-legend-row">
        <span className="eq-legend-item">
          <span className="eq-legend-swatch" style={{ background: '#c25e2c' }} /> Claude
        </span>
        <span className="eq-legend-item">
          <span className="eq-legend-swatch" style={{ background: 'var(--eq-ink-1)' }} /> Codex
        </span>
        <span className="eq-legend-item">
          <span className="eq-legend-swatch" style={{ background: '#0066ff' }} /> Antigravity
        </span>
        <span className="eq-legend-item">
          <span className="eq-legend-swatch" style={{ background: 'var(--eq-green)' }} /> {t('Economia Equinox (linha)', 'Equinox savings (line)')}
        </span>
      </div>
    </div>
  );
}
