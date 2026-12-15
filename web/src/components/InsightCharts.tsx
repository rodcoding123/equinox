import { useState } from 'react';
import {
  DailyTrendPoint,
  ProviderContextDiet,
  QuadrantPoint,
  fmtTokens,
} from '../api';

export function providerColor(provider: string, kind?: string): string {
  const p = provider.toLowerCase();
  if (kind === 'local' || p === 'local') return '#1e8e3e';
  if (p.includes('claude')) return '#c25e2c';
  if (p.includes('codex')) return '#1d1d1f';
  if (p.includes('gemini') || p.includes('anti')) return '#0071e3';
  return '#6e6e73';
}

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
        stroke="rgba(0,0,0,0.08)"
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
        fill="#1d1d1f"
        style={{ fontVariantNumeric: 'tabular-nums' }}
      >
        {clamped}
      </text>
    </svg>
  );
}

export function QuadrantScatterChart({ points }: { points: QuadrantPoint[] }) {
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
    return <div className="eq-empty">Sem dados suficientes ainda para o gráfico de eficiência.</div>;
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
          <div style={{ fontWeight: 600 }}>{hovered.label}</div>
          <div>
            Qualidade: <b>{Math.round(hovered.quality_score)}/100</b> · Média:{' '}
            <b>{fmtTokens(hovered.avg_tokens_per_task)} tok/tarefa</b>
          </div>
          <div style={{ opacity: 0.78 }}>
            {hovered.tasks_count} {hovered.kind === 'local' ? 'Work Orders' : 'tarefas reais'}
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
          Zona Ideal (alta qualidade · baixo custo)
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
                stroke="rgba(0,0,0,0.06)"
                strokeDasharray={v === 0 ? undefined : '3 3'}
              />
              <text x={padL - 8} y={y + 3.5} textAnchor="end" fontSize={10} fill="#86868b">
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
                  stroke="rgba(0,0,0,0.045)"
                  strokeDasharray="2 3"
                />
                <text x={x} y={h - 18} textAnchor="middle" fontSize={10} fill="#86868b">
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
          fill="#86868b"
          fontWeight="500"
        >
          Tokens médios por tarefa (escala log → menor é mais econômico)
        </text>

        {/* Points */}
        {points.map((pt, i) => {
          const cx = xPos(pt.avg_tokens_per_task);
          const cy = yPos(pt.quality_score);
          const radius = 6.5 + Math.sqrt(pt.tasks_count / maxTasks) * 9.5;
          const color = providerColor(pt.provider, pt.kind);
          const isHovered = hoverIdx === i;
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
                stroke="#ffffff"
                strokeWidth={2}
              />
              <text
                x={cx > padL + plotW * 0.78 ? cx + radius : cx}
                y={cy < padT + 26 ? cy + radius + 13 : cy - radius - 5}
                textAnchor={cx > padL + plotW * 0.78 ? 'end' : 'middle'}
                fontSize={10.5}
                fontWeight="600"
                fill="#1d1d1f"
              >
                {pt.label.length > 20 ? `${pt.label.slice(0, 19)}…` : pt.label}
              </text>
            </g>
          );
        })}
      </svg>

      <div className="eq-legend-row">
        <span className="eq-legend-item">
          <span className="eq-legend-swatch" style={{ background: '#c25e2c' }} /> Claude
        </span>
        <span className="eq-legend-item">
          <span className="eq-legend-swatch" style={{ background: '#1d1d1f' }} /> Codex
        </span>
        <span className="eq-legend-item">
          <span className="eq-legend-swatch" style={{ background: '#0071e3' }} /> Antigravity
        </span>
        <span className="eq-legend-item">
          <span className="eq-legend-swatch" style={{ background: '#1e8e3e' }} /> GPU Local (grátis)
        </span>
      </div>
    </div>
  );
}

export function DailyTrendChart({ series }: { series: DailyTrendPoint[] }) {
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
    return <div className="eq-empty">Sem série diária registrada neste período.</div>;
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
            Assinaturas:{' '}
            <b>
              {fmtTokens(hovered.claude_tokens + hovered.codex_tokens + hovered.gemini_tokens)}
            </b>{' '}
            · Poupados: <b style={{ color: '#6ee7b7' }}>{fmtTokens(hovered.saved_tokens)}</b>
          </div>
          <div style={{ opacity: 0.78 }}>
            {hovered.tasks_count} tarefas · {hovered.work_orders} WOs · Qualidade{' '}
            {Math.round(hovered.avg_quality)}
          </div>
        </div>
      )}

      <svg
        viewBox={`0 0 ${w} ${h}`}
        style={{ width: '100%', height: 'auto', display: 'block' }}
        role="img"
        aria-label="Consumo diário por provedor e economia local"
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
                stroke="rgba(0,0,0,0.06)"
                strokeDasharray={frac === 0 ? undefined : '3 3'}
              />
              <text x={padL - 8} y={y + 3.5} textAnchor="end" fontSize={10} fill="#86868b">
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
                fill={hoverIdx === i ? 'rgba(0,0,0,0.03)' : 'transparent'}
              />
              {hClaude > 0.5 && (
                <rect x={x} y={yClaude} width={barW} height={hClaude} rx={2} fill="#c25e2c" />
              )}
              {hCodex > 0.5 && (
                <rect x={x} y={yCodex} width={barW} height={hCodex} rx={2} fill="#1d1d1f" />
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
                <text x={xCenter} y={h - 8} textAnchor="middle" fontSize={9.5} fill="#86868b">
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
          <span className="eq-legend-swatch" style={{ background: '#1d1d1f' }} /> Codex
        </span>
        <span className="eq-legend-item">
          <span className="eq-legend-swatch" style={{ background: '#0071e3' }} /> Antigravity
        </span>
        <span className="eq-legend-item">
          <span className="eq-legend-swatch" style={{ background: '#1e8e3e' }} /> Poupados (GPU local)
        </span>
      </div>
    </div>
  );
}

export function Turn0DietBars({ providers }: { providers: ProviderContextDiet[] }) {
  const maxTurn0 = Math.max(10_000, ...providers.map((p) => p.total_turn0_tokens));

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
      {providers.map((p) => {
        const mcpPct = Math.min(100, (p.estimated_mcp_tokens / maxTurn0) * 100);
        const rulesPct = Math.min(100 - mcpPct, (p.rules_tokens / maxTurn0) * 100);
        const pillClass =
          p.status === 'bloated' ? 'red' : p.status === 'moderate' ? 'amber' : 'green';
        const pillLabel =
          p.status === 'bloated' ? 'Pesado' : p.status === 'moderate' ? 'Moderado' : 'Enxuto';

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
                <b>~{fmtTokens(p.total_turn0_tokens)}</b> tok no Turno 0 ({p.mcp_count} MCPs ·{' '}
                {p.rules_words} palavras de regras)
              </div>
            </div>

            <div
              style={{
                height: 9,
                borderRadius: 999,
                background: 'rgba(0,0,0,0.07)',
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
                title={`Schemas MCP: ~${fmtTokens(p.estimated_mcp_tokens)} tokens`}
              />
              <div
                style={{
                  width: `${rulesPct}%`,
                  background: '#f59e0b',
                  height: '100%',
                }}
                title={`Regras (${p.rules_file}): ~${fmtTokens(p.rules_tokens)} tokens`}
              />
            </div>

            {p.mcp_names.length > 0 && (
              <div style={{ marginTop: 8, fontSize: 12, color: 'var(--eq-ink-3)' }}>
                MCPs ativos ({p.mcp_count}):{' '}
                <span className="mono">
                  {p.mcp_names.slice(0, 8).join(', ')}
                  {p.mcp_names.length > 8 ? ` +${p.mcp_names.length - 8} mais` : ''}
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
