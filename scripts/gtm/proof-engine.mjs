#!/usr/bin/env node
/**
 * Equinox Proof Engine (Stage 4 GTM Automation #1)
 * Reads ONLY anonymized aggregate metrics from ~/.equinox/equinox.db
 * using `events` as the single authoritative token-savings ledger (zero double-counting),
 * allowlists provider labels, sanitizes model tags, and escapes Markdown.
 */
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const OUT_DIR = path.join(__dirname, 'out');
const KNOWN_PROVIDERS = new Set(['claude', 'codex', 'gemini', 'cli']);
const SAFE_MODEL_RE = /^[A-Za-z0-9._:/-]{1,64}$/;

function parseArgs(argv) {
  const args = { dbPath: '', outDir: OUT_DIR };
  for (let i = 0; i < argv.length; i += 1) {
    const flag = argv[i];
    if (flag === '--db' || flag === '--out') {
      const val = argv[i + 1];
      if (!val || val.startsWith('--')) {
        console.error(`Missing value for ${flag}`);
        process.exit(2);
      }
      if (flag === '--db') args.dbPath = val;
      else args.outDir = val;
      i += 1;
    } else {
      console.error(`Unknown argument: ${flag}`);
      process.exit(2);
    }
  }
  if (!args.dbPath) {
    const home = process.env.EQUINOX_HOME || path.join(os.homedir(), '.equinox');
    args.dbPath = path.join(home, 'equinox.db');
  }
  return args;
}

function fmtTokens(n) {
  const v = Number(n) || 0;
  if (v >= 1_000_000) return `${(v / 1_000_000).toFixed(2)}M`;
  if (v >= 1_000) return `${(v / 1_000).toFixed(1)}k`;
  return String(Math.round(v));
}

function fmtUsd(val, decimals = 3) {
  const n = Number(val) || 0;
  const sign = n < 0 ? '-' : '';
  return `${sign}$${Math.abs(n).toFixed(decimals)}`;
}

function fmtSignedUsd(val, decimals = 3) {
  const n = Number(val) || 0;
  const sign = n > 0 ? '+' : n < 0 ? '-' : '';
  return `${sign}$${Math.abs(n).toFixed(decimals)}`;
}

function sanitizeProvider(raw) {
  const p = String(raw || '').trim().toLowerCase();
  return KNOWN_PROVIDERS.has(p) ? p : 'other';
}

function sanitizeModel(raw) {
  const m = String(raw || '').trim();
  return SAFE_MODEL_RE.test(m) ? m : 'custom_local_model';
}

function escapeMd(str) {
  return String(str).replace(/[\\`*_{}[\]()#+\-.!|]/g, '\\$&');
}

function main() {
  const { dbPath, outDir } = parseArgs(process.argv.slice(2));
  if (!fs.existsSync(dbPath)) {
    console.error(`Equinox DB not found at ${dbPath}. Run 'equinox serve' first or pass --db <path>.`);
    process.exit(1);
  }

  fs.mkdirSync(outDir, { recursive: true });
  const db = new DatabaseSync(dbPath, { readOnly: true });

  try {
    // Authoritative counts — filtered strictly to assigned_engine='local' for local work order metrics
    const counts = {
      local_work_orders_total: db
        .prepare("SELECT COUNT(*) AS c FROM work_orders WHERE assigned_engine = 'local'")
        .get().c,
      local_work_orders_succeeded: db
        .prepare("SELECT COUNT(*) AS c FROM work_orders WHERE assigned_engine = 'local' AND status IN ('succeeded', 'applied')")
        .get().c,
      events_total: db.prepare('SELECT COUNT(*) AS c FROM events').get().c,
      peer_messages_total: db.prepare('SELECT COUNT(*) AS c FROM agent_messages').get().c,
      file_leases_total: db.prepare('SELECT COUNT(*) AS c FROM agent_file_leases').get().c,
      shared_memories_total: db.prepare('SELECT COUNT(*) AS c FROM memories').get().c,
      handoffs_total: db.prepare('SELECT COUNT(*) AS c FROM session_handoffs').get().c,
      trajectory_runs_total: db.prepare('SELECT COUNT(*) AS c FROM adaptive_trajectory').get().c,
    };

    // Single authoritative source (`events` already records `offload` work orders + CLI filter + compression -> ZERO double-counting!)
    const eventTokens = db
      .prepare(`
        SELECT
          COALESCE(SUM(tokens_local), 0) AS total_local_tokens,
          COALESCE(SUM(tokens_saved), 0) AS total_frontier_saved
        FROM events
      `)
      .get();

    const byEventKind = db
      .prepare(`
        SELECT
          kind,
          COUNT(*) AS events_count,
          COALESCE(SUM(tokens_saved), 0) AS tokens_saved,
          COALESCE(SUM(tokens_local), 0) AS tokens_local
        FROM events
        WHERE tokens_saved > 0 OR tokens_local > 0
        GROUP BY kind
        ORDER BY tokens_saved DESC
      `)
      .all();

    const avgLocalWo = db
      .prepare(`
        SELECT ROUND(AVG(CASE WHEN duration_ms > 0 THEN duration_ms END), 0) AS avg_duration_ms
        FROM work_orders
        WHERE assigned_engine = 'local'
      `)
      .get();

    // Allowlist calling provider names and aggregate safely
    const rawByProvider = db
      .prepare(`
        SELECT
          requested_by AS provider,
          COUNT(*) AS jobs,
          SUM(CASE WHEN status IN ('succeeded', 'applied') THEN 1 ELSE 0 END) AS ok_jobs,
          COALESCE(SUM(frontier_tokens_saved), 0) AS frontier_tokens_saved
        FROM work_orders
        WHERE assigned_engine = 'local'
        GROUP BY requested_by
      `)
      .all();

    const providerMap = new Map();
    for (const row of rawByProvider) {
      const key = sanitizeProvider(row.provider);
      const cur = providerMap.get(key) || { provider: key, jobs: 0, ok_jobs: 0, frontier_tokens_saved: 0 };
      cur.jobs += Number(row.jobs || 0);
      cur.ok_jobs += Number(row.ok_jobs || 0);
      cur.frontier_tokens_saved += Number(row.frontier_tokens_saved || 0);
      providerMap.set(key, cur);
    }
    const byProvider = [...providerMap.values()].sort((a, b) => b.jobs - a.jobs);

    // Suppress tiny groups (runs < 2) and sanitize model tags
    const rawByModelLevel = db
      .prepare(`
        SELECT
          local_model,
          level,
          COUNT(*) AS runs,
          ROUND(100.0 * SUM(CASE WHEN first_pass_ok = 1 THEN 1 ELSE 0 END) / COUNT(*), 1) AS first_pass_pct,
          ROUND(SUM(gross_saved_usd), 3) AS gross_saved_usd,
          ROUND(SUM(spec_review_cost_usd + rework_cost_usd + energy_cost_usd), 3) AS review_and_overhead_usd,
          ROUND(SUM(net_roi_usd), 3) AS net_roi_usd
        FROM adaptive_trajectory
        GROUP BY local_model, level
        HAVING COUNT(*) >= 2
        ORDER BY net_roi_usd DESC, runs DESC
        LIMIT 12
      `)
      .all();

    const byModelLevel = rawByModelLevel.map((r) => ({
      local_model: sanitizeModel(r.local_model),
      level: Math.trunc(Number(r.level) || 0),
      runs: Number(r.runs || 0),
      first_pass_pct: Number(r.first_pass_pct || 0),
      gross_saved_usd: Number(r.gross_saved_usd || 0),
      review_and_overhead_usd: Number(r.review_and_overhead_usd || 0),
      net_roi_usd: Number(r.net_roi_usd || 0),
    }));

    const totalFrontierSaved = Number(eventTokens.total_frontier_saved || 0);
    const totalLocalTokens = Number(eventTokens.total_local_tokens || 0);

    const summary = {
      generated_at: new Date().toISOString(),
      accounting_note: 'Token totals are read exclusively from the events ledger (no cross-table double counting). Provider names are allowlisted; groups with <2 runs are suppressed.',
      counts,
      tokens: {
        total_frontier_tokens_saved: totalFrontierSaved,
        total_local_gpu_tokens: totalLocalTokens,
        avg_local_work_order_duration_ms: Number(avgLocalWo.avg_duration_ms || 0),
      },
      by_event_kind: byEventKind,
      by_provider: byProvider,
      by_model_level: byModelLevel,
    };

    const jsonPath = path.join(outDir, 'proof-summary.json');
    fs.writeFileSync(jsonPath, JSON.stringify(summary, null, 2), 'utf8');

    const modelRows = byModelLevel
      .map(
        (r) =>
          `| \`${escapeMd(r.local_model)}\` | L${r.level} | ${r.runs} | ${r.first_pass_pct}% | ${fmtUsd(r.gross_saved_usd)} | ${fmtUsd(r.review_and_overhead_usd)} | **${fmtSignedUsd(r.net_roi_usd)}** |`
      )
      .join('\n');

    const providerRows = byProvider
      .map(
        (p) =>
          `| \`${escapeMd(p.provider)}\` | ${p.jobs} | ${p.ok_jobs} (${p.jobs ? Math.round((p.ok_jobs / p.jobs) * 100) : 0}%) | ${fmtTokens(p.frontier_tokens_saved)} |`
      )
      .join('\n');

    const md = `# Equinox — Anonymized Production Telemetry Proof

> Generated: \`${summary.generated_at}\`
> Accounting: Single authoritative \`events\` ledger (zero work-order/event double counting). Provider identifiers are allowlisted and groups with <2 runs are suppressed.

## Headline Totals

- **Frontier tokens saved (authoritative \`events\` ledger):** **${fmtTokens(totalFrontierSaved)} tokens**
- **Local GPU tokens executed at $0 API cost:** **${fmtTokens(totalLocalTokens)} tokens**
- **Local GPU Work Orders completed:** **${counts.local_work_orders_succeeded} / ${counts.local_work_orders_total}** (avg ${(Number(avgLocalWo.avg_duration_ms || 0) / 1000).toFixed(1)}s)
- **Cross-provider coordination:** **${counts.peer_messages_total}** peer inbox messages · **${counts.file_leases_total}** advisory file leases · **${counts.handoffs_total}** structured handoffs · **${counts.shared_memories_total}** shared SQLite memories

## Local GPU Offload by Calling Provider

| Calling Provider | Local Jobs | Succeeded / Applied | Work-Order Tokens Saved |
|---|---:|---:|---:|
${providerRows || '| (none yet) | 0 | 0 | 0 |'}

## Honest Net ROI by Local Model × Complexity Tier (Groups ≥ 2 Runs)

*Includes frontier review overhead, rework cost, and local electricity — showing where local 8B–14B models win (L0–L2) and where frontier stays in charge (L3+).*

| Local Model | Tier | Runs | 1st-Pass | Gross Saved | Review + Rework | Net ROI |
|---|---|---:|---:|---:|---:|---:|
${modelRows || '| (no multi-run trajectory groups yet) | — | 0 | 0% | $0.000 | $0.000 | $0.000 |'}

---
*Ready for human review prior to publishing. Website & live GPU leaderboard: https://equinox.outfight.studio*
`;

    const mdPath = path.join(outDir, 'proof-report.md');
    fs.writeFileSync(mdPath, md, 'utf8');
    console.log(`PROOF_ENGINE_OK: wrote ${mdPath} and ${jsonPath}`);
    console.log(
      `Summary (authoritative events ledger): saved=${fmtTokens(totalFrontierSaved)} tok | local_wo=${counts.local_work_orders_succeeded}/${counts.local_work_orders_total} | leases=${counts.file_leases_total} | msgs=${counts.peer_messages_total}`
    );
  } finally {
    db.close();
  }
}

main();
