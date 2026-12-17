import fs from 'node:fs';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';

const MAX_COMMUNITY_BENCHMARKS = 10_000;

const OFFICIAL_BASELINE_BENCHMARKS = [
  {
    id: 'bench_base_rnj1_4080s',
    gpu_name: 'NVIDIA RTX 4080 SUPER',
    vram_gb: 16,
    os: 'Windows 11',
    model_tag: 'rnj-1:latest',
    role: 'coder',
    edit_pass_rate: 100.0,
    edit_tasks_passed: 2,
    edit_tasks_total: 2,
    tok_per_sec: 54.2,
    latency_ms: 8100,
    vram_used_gb: 5.1,
    equinox_version: '5.15.0',
    verified_source: 'official_baseline',
    notes: '2-task deterministic editing smoke suite (JS unit test + GDScript syntax check via replace_lines).',
    created_at: '2026-12-17T06:40:00Z',
  },
  {
    id: 'bench_base_granite4_4080s',
    gpu_name: 'NVIDIA RTX 4080 SUPER',
    vram_gb: 16,
    os: 'Windows 11',
    model_tag: 'granite4:tiny-h',
    role: 'compressor',
    edit_pass_rate: 0.0,
    edit_tasks_passed: 0,
    edit_tasks_total: 2,
    tok_per_sec: 79.4,
    latency_ms: 4200,
    vram_used_gb: 4.2,
    equinox_version: '5.15.0',
    verified_source: 'official_baseline',
    notes: 'Fast context compression & Shadow Copilot pre-review role; fails multi-step code edits (0/2) -> paired with rnj-1.',
    created_at: '2026-12-17T06:42:00Z',
  },
  {
    id: 'bench_base_dual_4080s',
    gpu_name: 'NVIDIA RTX 4080 SUPER',
    vram_gb: 16,
    os: 'Windows 11',
    model_tag: 'granite4:tiny-h + rnj-1:latest',
    role: 'dual',
    edit_pass_rate: 100.0,
    edit_tasks_passed: 2,
    edit_tasks_total: 2,
    tok_per_sec: 66.8,
    latency_ms: 6800,
    vram_used_gb: 9.3,
    equinox_version: '5.15.0',
    verified_source: 'official_baseline',
    notes: 'Recommended 16 GB VRAM dual-role pair: 9.3 GB combined VRAM with 6.7 GB headroom (zero RAM spill).',
    created_at: '2026-12-17T06:45:00Z',
  },
  {
    id: 'bench_base_qwen35_4080s',
    gpu_name: 'NVIDIA RTX 4080 SUPER',
    vram_gb: 16,
    os: 'Windows 11',
    model_tag: 'qwen3.5:9b',
    role: 'coder',
    edit_pass_rate: 87.0,
    edit_tasks_passed: 47,
    edit_tasks_total: 54,
    tok_per_sec: 46.5,
    latency_ms: 14900,
    vram_used_gb: 6.6,
    equinox_version: '5.14.6',
    verified_source: 'official_baseline',
    notes: 'Live L1 atomic work-order telemetry across 54 real coding slices (positive net ROI at L0-L2; saturates at L3+).',
    created_at: '2026-12-16T22:15:00Z',
  },
  {
    id: 'bench_base_cogito14b_4080s',
    gpu_name: 'NVIDIA RTX 4080 SUPER',
    vram_gb: 16,
    os: 'Windows 11',
    model_tag: 'cogito:14b',
    role: 'coder',
    edit_pass_rate: 91.0,
    edit_tasks_passed: 10,
    edit_tasks_total: 11,
    tok_per_sec: 34.1,
    latency_ms: 19400,
    vram_used_gb: 9.0,
    equinox_version: '5.14.6',
    verified_source: 'official_baseline',
    notes: 'High accuracy on L1 slices; heavier 9 GB footprint leaves less simultaneous VRAM for fast companion model.',
    created_at: '2026-12-16T20:10:00Z',
  },
];

export function openSiteDb(dbPath) {
  fs.mkdirSync(path.dirname(dbPath), { recursive: true });
  const db = new DatabaseSync(dbPath);
  db.exec(`
    PRAGMA journal_mode = WAL;
    PRAGMA busy_timeout = 5000;
    PRAGMA foreign_keys = ON;

    CREATE TABLE IF NOT EXISTS benchmarks (
      id TEXT PRIMARY KEY,
      gpu_name TEXT NOT NULL,
      vram_gb REAL NOT NULL,
      os TEXT NOT NULL,
      model_tag TEXT NOT NULL,
      role TEXT NOT NULL CHECK(role IN ('coder', 'compressor', 'dual')),
      edit_pass_rate REAL NOT NULL,
      edit_tasks_passed INTEGER NOT NULL,
      edit_tasks_total INTEGER NOT NULL,
      tok_per_sec REAL NOT NULL,
      latency_ms INTEGER NOT NULL,
      vram_used_gb REAL NOT NULL,
      equinox_version TEXT NOT NULL,
      verified_source TEXT NOT NULL CHECK(verified_source IN ('official_baseline', 'community_opt_in')),
      notes TEXT NOT NULL DEFAULT '',
      created_at TEXT NOT NULL
    );

    CREATE INDEX IF NOT EXISTS idx_benchmarks_rank ON benchmarks(edit_pass_rate DESC, edit_tasks_total DESC, tok_per_sec DESC);
    CREATE INDEX IF NOT EXISTS idx_benchmarks_role_rank ON benchmarks(role, edit_pass_rate DESC, tok_per_sec DESC);
    CREATE INDEX IF NOT EXISTS idx_benchmarks_created ON benchmarks(created_at DESC);

    CREATE TABLE IF NOT EXISTS checkout_orders (
      stripe_session_id TEXT PRIMARY KEY,
      tier TEXT NOT NULL CHECK(tier IN ('individual', 'company')),
      seats INTEGER NOT NULL,
      expected_amount_cents INTEGER NOT NULL,
      currency TEXT NOT NULL,
      mode TEXT NOT NULL CHECK(mode IN ('test', 'live')),
      redeem_token_hash TEXT NOT NULL,
      created_at TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS licenses (
      id TEXT PRIMARY KEY,
      stripe_session_id TEXT UNIQUE NOT NULL,
      payment_intent_id TEXT,
      tier TEXT NOT NULL CHECK(tier IN ('individual', 'company')),
      seats INTEGER NOT NULL,
      email TEXT NOT NULL,
      amount_cents INTEGER NOT NULL,
      currency TEXT NOT NULL,
      mode TEXT NOT NULL CHECK(mode IN ('test', 'live')),
      status TEXT NOT NULL DEFAULT 'active' CHECK(status IN ('active', 'revoked')),
      revoked_reason TEXT,
      issued_at INTEGER NOT NULL,
      updates_until INTEGER NOT NULL,
      license_key TEXT NOT NULL,
      created_at TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS revocations (
      ref_key TEXT PRIMARY KEY,
      reason TEXT NOT NULL,
      created_at TEXT NOT NULL
    );

    CREATE INDEX IF NOT EXISTS idx_licenses_pi ON licenses(payment_intent_id);
  `);

  const insertSeed = db.prepare(`
    INSERT OR IGNORE INTO benchmarks (
      id, gpu_name, vram_gb, os, model_tag, role,
      edit_pass_rate, edit_tasks_passed, edit_tasks_total,
      tok_per_sec, latency_ms, vram_used_gb,
      equinox_version, verified_source, notes, created_at
    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
  `);

  for (const row of OFFICIAL_BASELINE_BENCHMARKS) {
    insertSeed.run(
      row.id,
      row.gpu_name,
      row.vram_gb,
      row.os,
      row.model_tag,
      row.role,
      row.edit_pass_rate,
      row.edit_tasks_passed,
      row.edit_tasks_total,
      row.tok_per_sec,
      row.latency_ms,
      row.vram_used_gb,
      row.equinox_version,
      row.verified_source,
      row.notes,
      row.created_at
    );
  }

  return db;
}

export function listBenchmarks(db, { role, search, sort } = {}) {
  const conditions = [];
  const params = [];

  if (role && ['coder', 'compressor', 'dual'].includes(role)) {
    conditions.push('role = ?');
    params.push(role);
  }
  if (search && String(search).trim()) {
    const q = `%${String(search).trim().toLowerCase().slice(0, 80)}%`;
    conditions.push('(LOWER(gpu_name) LIKE ? OR LOWER(model_tag) LIKE ? OR LOWER(os) LIKE ?)');
    params.push(q, q, q);
  }

  const whereSql = conditions.length ? `WHERE ${conditions.join(' AND ')}` : '';
  const orderSql =
    sort === 'speed'
      ? 'ORDER BY tok_per_sec DESC, edit_pass_rate DESC'
      : sort === 'recent'
        ? 'ORDER BY created_at DESC'
        : 'ORDER BY edit_pass_rate DESC, edit_tasks_total DESC, tok_per_sec DESC';

  const rows = db
    .prepare(`SELECT * FROM benchmarks ${whereSql} ${orderSql} LIMIT 200`)
    .all(...params);

  const summary = db
    .prepare(`
      SELECT
        COUNT(*) AS total_runs,
        COUNT(DISTINCT LOWER(gpu_name)) AS unique_gpus,
        COUNT(DISTINCT LOWER(model_tag)) AS unique_models,
        SUM(CASE WHEN verified_source = 'community_opt_in' THEN 1 ELSE 0 END) AS community_runs
      FROM benchmarks
    `)
    .get();

  return { rows, summary };
}

export function insertBenchmark(db, row) {
  const communityCount = db
    .prepare("SELECT COUNT(*) AS c FROM benchmarks WHERE verified_source = 'community_opt_in'")
    .get().c;
  if (communityCount >= MAX_COMMUNITY_BENCHMARKS) {
    // Bounded storage protection for shared Hetzner disk: prune oldest community rows
    db.prepare(`
      DELETE FROM benchmarks WHERE id IN (
        SELECT id FROM benchmarks WHERE verified_source = 'community_opt_in'
        ORDER BY created_at ASC LIMIT 200
      )
    `).run();
  }

  db.prepare(`
    INSERT INTO benchmarks (
      id, gpu_name, vram_gb, os, model_tag, role,
      edit_pass_rate, edit_tasks_passed, edit_tasks_total,
      tok_per_sec, latency_ms, vram_used_gb,
      equinox_version, verified_source, notes, created_at
    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'community_opt_in', ?, ?)
  `).run(
    row.id,
    row.gpu_name,
    row.vram_gb,
    row.os,
    row.model_tag,
    row.role,
    row.edit_pass_rate,
    row.edit_tasks_passed,
    row.edit_tasks_total,
    row.tok_per_sec,
    row.latency_ms,
    row.vram_used_gb,
    row.equinox_version,
    row.notes,
    row.created_at
  );
  return db.prepare('SELECT * FROM benchmarks WHERE id = ?').get(row.id);
}

export function saveCheckoutOrder(db, order) {
  // Prune abandoned checkout orders older than 7 days to keep SQLite bounded on shared disk
  const cutoff = new Date(Date.now() - 7 * 86_400 * 1000).toISOString();
  db.prepare('DELETE FROM checkout_orders WHERE created_at < ?').run(cutoff);

  db.prepare(`
    INSERT OR REPLACE INTO checkout_orders (
      stripe_session_id, tier, seats, expected_amount_cents, currency, mode, redeem_token_hash, created_at
    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
  `).run(
    order.stripe_session_id,
    order.tier,
    order.seats,
    order.expected_amount_cents,
    order.currency,
    order.mode,
    order.redeem_token_hash,
    order.created_at
  );
}

export function getCheckoutOrder(db, stripeSessionId) {
  return db
    .prepare('SELECT * FROM checkout_orders WHERE stripe_session_id = ?')
    .get(stripeSessionId);
}

export function getLicenseByStripeSession(db, stripeSessionId) {
  return db
    .prepare('SELECT * FROM licenses WHERE stripe_session_id = ?')
    .get(stripeSessionId);
}

export function saveLicenseIdempotent(db, rec) {
  db.prepare(`
    INSERT OR IGNORE INTO licenses (
      id, stripe_session_id, payment_intent_id, tier, seats, email,
      amount_cents, currency, mode, status, issued_at, updates_until,
      license_key, created_at
    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'active', ?, ?, ?, ?)
  `).run(
    rec.id,
    rec.stripe_session_id,
    rec.payment_intent_id || null,
    rec.tier,
    rec.seats,
    rec.email,
    rec.amount_cents,
    rec.currency,
    rec.mode,
    rec.issued_at,
    rec.updates_until,
    rec.license_key,
    rec.created_at
  );
  return getLicenseByStripeSession(db, rec.stripe_session_id);
}

export function revokeLicenseByPaymentIntentOrSession(db, { paymentIntentId, stripeSessionId, reason }) {
  const now = new Date().toISOString();
  const upsertRev = db.prepare(
    'INSERT OR REPLACE INTO revocations (ref_key, reason, created_at) VALUES (?, ?, ?)'
  );
  if (stripeSessionId) {
    upsertRev.run(`cs:${stripeSessionId}`, reason, now);
    db.prepare("UPDATE licenses SET status = 'revoked', revoked_reason = ? WHERE stripe_session_id = ?").run(
      reason,
      stripeSessionId
    );
  }
  if (paymentIntentId) {
    upsertRev.run(`pi:${paymentIntentId}`, reason, now);
    db.prepare("UPDATE licenses SET status = 'revoked', revoked_reason = ? WHERE payment_intent_id = ?").run(
      reason,
      paymentIntentId
    );
  }
}

export function findRevocation(db, { paymentIntentId, stripeSessionId }) {
  if (stripeSessionId) {
    const r = db.prepare('SELECT reason FROM revocations WHERE ref_key = ?').get(`cs:${stripeSessionId}`);
    if (r) return r.reason;
  }
  if (paymentIntentId) {
    const r = db.prepare('SELECT reason FROM revocations WHERE ref_key = ?').get(`pi:${paymentIntentId}`);
    if (r) return r.reason;
  }
  return null;
}
