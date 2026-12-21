import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';

const MAX_COMMUNITY_BENCHMARKS = 10_000;
const MAX_BENCH_OBSERVATIONS = 250_000;
const MAX_DIAGNOSTIC_REPORTS = 20_000;
const DAILY_INSTALL_OBSERVATION_CAP = 50;
export const QUORUM_MIN_OBSERVATIONS = 30;
export const QUORUM_MIN_INSTALLS = 5;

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

    CREATE TABLE IF NOT EXISTS telemetry_installs (
      install_id TEXT PRIMARY KEY,
      client_channel TEXT NOT NULL,
      trust_tier TEXT NOT NULL,
      os_family TEXT NOT NULL,
      os_version_bucket TEXT NOT NULL,
      arch TEXT NOT NULL,
      cpu_cores INTEGER NOT NULL,
      cpu_vendor TEXT NOT NULL,
      ram_total_gb INTEGER NOT NULL,
      gpu_vendor TEXT NOT NULL,
      gpu_model_norm TEXT NOT NULL,
      vram_total_gb REAL NOT NULL,
      installed_backends_json TEXT NOT NULL DEFAULT '[]',
      detected_clis_json TEXT NOT NULL DEFAULT '[]',
      equinox_version TEXT NOT NULL,
      first_seen_at TEXT NOT NULL,
      last_seen_at TEXT NOT NULL,
      observations_total INTEGER NOT NULL DEFAULT 0
    );

    CREATE TABLE IF NOT EXISTS eqx_bench_observations (
      obs_id TEXT PRIMARY KEY,
      install_id TEXT NOT NULL,
      trust_tier TEXT NOT NULL,
      equinox_version TEXT NOT NULL,
      os_family TEXT NOT NULL,
      gpu_model_norm TEXT NOT NULL,
      vram_bucket TEXT NOT NULL,
      recorded_at_hour TEXT NOT NULL,
      recorded_day TEXT NOT NULL,
      engine_kind TEXT NOT NULL,
      backend TEXT NOT NULL,
      model_canonical TEXT NOT NULL,
      quantization TEXT NOT NULL,
      requested_by_provider TEXT NOT NULL,
      task_category TEXT NOT NULL,
      language_family TEXT NOT NULL,
      complexity_level INTEGER NOT NULL,
      files_bucket TEXT NOT NULL,
      spec_chars_bucket TEXT NOT NULL,
      diff_lines_added INTEGER NOT NULL,
      diff_lines_removed INTEGER NOT NULL,
      verification_tier TEXT NOT NULL,
      verify_passed INTEGER,
      applied INTEGER NOT NULL,
      first_pass_ok INTEGER NOT NULL,
      rework_detected INTEGER NOT NULL,
      rework_reason_code TEXT,
      failure_category TEXT,
      steps_taken INTEGER NOT NULL,
      tool_errors INTEGER NOT NULL,
      duration_ms INTEGER NOT NULL,
      tokens_in INTEGER NOT NULL,
      tokens_out INTEGER NOT NULL,
      tok_per_sec REAL NOT NULL,
      frontier_tokens_saved INTEGER NOT NULL,
      net_roi_usd REAL NOT NULL,
      quality_score INTEGER NOT NULL,
      system_load_level TEXT NOT NULL,
      gpu_util_pct INTEGER,
      ram_used_pct INTEGER NOT NULL,
      cpu_load_pct INTEGER NOT NULL,
      isolated_worktree INTEGER NOT NULL,
      created_at TEXT NOT NULL
    );

    CREATE INDEX IF NOT EXISTS idx_eqx_obs_model ON eqx_bench_observations(model_canonical, backend, vram_bucket);
    CREATE INDEX IF NOT EXISTS idx_eqx_obs_strat ON eqx_bench_observations(task_category, language_family, complexity_level, verification_tier);
    CREATE INDEX IF NOT EXISTS idx_eqx_obs_install_day ON eqx_bench_observations(install_id, recorded_day);
    CREATE INDEX IF NOT EXISTS idx_eqx_obs_created ON eqx_bench_observations(created_at DESC);

    CREATE TABLE IF NOT EXISTS eqx_frontier_rollups (
      install_id TEXT NOT NULL,
      window_day TEXT NOT NULL,
      provider TEXT NOT NULL,
      model_canonical TEXT NOT NULL,
      trust_tier TEXT NOT NULL,
      sessions_count INTEGER NOT NULL,
      tasks_count INTEGER NOT NULL,
      avg_tokens_per_task INTEGER NOT NULL,
      cache_hit_pct REAL NOT NULL,
      tool_error_rate_pct REAL NOT NULL,
      friction_rate_pct REAL NOT NULL,
      quality_score REAL NOT NULL,
      updated_at TEXT NOT NULL,
      PRIMARY KEY (install_id, window_day, provider, model_canonical)
    );

    CREATE TABLE IF NOT EXISTS beta_diagnostic_reports (
      id TEXT PRIMARY KEY,
      install_id TEXT NOT NULL,
      trust_tier TEXT NOT NULL,
      equinox_version TEXT NOT NULL,
      os_family TEXT NOT NULL,
      os_version_bucket TEXT NOT NULL,
      gpu_model_norm TEXT NOT NULL,
      vram_total_gb REAL NOT NULL,
      ram_total_gb INTEGER NOT NULL,
      trigger_kind TEXT NOT NULL,
      ram_free_gb_p50 REAL NOT NULL,
      ram_free_gb_min REAL NOT NULL,
      ram_used_pct_p50 INTEGER NOT NULL,
      ram_used_pct_p95 INTEGER NOT NULL,
      cpu_load_pct_p50 INTEGER NOT NULL,
      cpu_load_pct_p95 INTEGER NOT NULL,
      vram_used_pct_p50 INTEGER,
      vram_used_pct_p95 INTEGER,
      equinox_rss_mb REAL NOT NULL,
      uptime_secs INTEGER NOT NULL,
      work_orders_total_24h INTEGER NOT NULL,
      work_orders_succeeded_24h INTEGER NOT NULL,
      work_orders_applied_24h INTEGER NOT NULL,
      work_orders_failed_24h INTEGER NOT NULL,
      work_order_sla_timeouts_24h INTEGER NOT NULL,
      ram_guard_blocks_24h INTEGER NOT NULL,
      wddm_vram_guard_blocks_24h INTEGER NOT NULL,
      magnitude_evictions_24h INTEGER NOT NULL,
      orphaned_work_orders_24h INTEGER NOT NULL,
      scheduler_runs_ok_24h INTEGER NOT NULL,
      scheduler_runs_failed_24h INTEGER NOT NULL,
      scheduler_runs_skipped_24h INTEGER NOT NULL,
      engine_lifecycle_events_24h INTEGER NOT NULL,
      error_code_histogram_json TEXT NOT NULL,
      crash_fingerprints_json TEXT NOT NULL,
      created_at TEXT NOT NULL
    );

    CREATE INDEX IF NOT EXISTS idx_beta_diag_created ON beta_diagnostic_reports(created_at DESC);
    CREATE INDEX IF NOT EXISTS idx_beta_diag_install ON beta_diagnostic_reports(install_id, created_at DESC);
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

export function vramBucketFromGb(vramGb) {
  const v = Number(vramGb) || 0;
  if (v <= 0.5) return 'cpu_only';
  if (v <= 8.5) return 'le_8gb';
  if (v <= 12.5) return '12gb';
  if (v <= 16.5) return '16gb';
  if (v <= 24.5) return '24gb';
  return '32gb_plus';
}

/**
 * Exact 95% Wilson score confidence interval (percentages 0..100) for binomial proportion k/n.
 */
export function wilsonInterval95(k, n) {
  if (!n || n <= 0) {
    return { rate: 0, ci95_low: 0, ci95_high: 0 };
  }
  const z = 1.95996398454;
  const p = Math.max(0, Math.min(1, k / n));
  const z2 = z * z;
  const denom = 1 + z2 / n;
  const center = (p + z2 / (2 * n)) / denom;
  const half = (z / denom) * Math.sqrt((p * (1 - p)) / n + z2 / (4 * n * n));
  return {
    rate: Number((p * 100).toFixed(1)),
    ci95_low: Number((Math.max(0, center - half) * 100).toFixed(1)),
    ci95_high: Number((Math.min(1, center + half) * 100).toFixed(1)),
  };
}

function medianNumeric(arr) {
  if (!arr.length) return 0;
  const sorted = [...arr].sort((a, b) => a - b);
  const mid = Math.floor(sorted.length / 2);
  return sorted.length % 2 === 1 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2;
}

export function hasActiveLicenseFingerprint(db, fingerprintHex) {
  if (!fingerprintHex || !/^[a-f0-9]{16}$/i.test(fingerprintHex)) return false;
  const rows = db.prepare("SELECT id FROM licenses WHERE status = 'active'").all();
  // Compare sha256(license.id)[..16] without exposing raw license IDs
  for (const r of rows) {
    const h = cryptoHashHex16(r.id);
    if (h === fingerprintHex.toLowerCase()) return true;
  }
  return false;
}

function cryptoHashHex16(s) {
  return crypto.createHash('sha256').update(String(s)).digest('hex').slice(0, 16);
}

export function ingestTelemetryBatch(db, batch) {
  const now = new Date().toISOString();
  const hw = batch.hardware;
  const vramBucket = vramBucketFromGb(hw.vram_total_gb);

  // Bounded storage protection on shared Hetzner disk
  const obsTotal = db.prepare('SELECT COUNT(*) AS c FROM eqx_bench_observations').get().c;
  if (obsTotal >= MAX_BENCH_OBSERVATIONS) {
    db.prepare(`
      DELETE FROM eqx_bench_observations WHERE obs_id IN (
        SELECT obs_id FROM eqx_bench_observations ORDER BY created_at ASC LIMIT 2000
      )
    `).run();
  }

  let observationsInserted = 0;
  let observationsDeduped = 0;
  const insertObs = db.prepare(`
    INSERT OR IGNORE INTO eqx_bench_observations (
      obs_id, install_id, trust_tier, equinox_version, os_family, gpu_model_norm, vram_bucket,
      recorded_at_hour, recorded_day, engine_kind, backend, model_canonical, quantization,
      requested_by_provider, task_category, language_family, complexity_level,
      files_bucket, spec_chars_bucket, diff_lines_added, diff_lines_removed,
      verification_tier, verify_passed, applied, first_pass_ok, rework_detected,
      rework_reason_code, failure_category, steps_taken, tool_errors, duration_ms,
      tokens_in, tokens_out, tok_per_sec, frontier_tokens_saved, net_roi_usd,
      quality_score, system_load_level, gpu_util_pct, ram_used_pct, cpu_load_pct,
      isolated_worktree, created_at
    ) VALUES (
      ?, ?, ?, ?, ?, ?, ?,
      ?, ?, ?, ?, ?, ?,
      ?, ?, ?, ?,
      ?, ?, ?, ?,
      ?, ?, ?, ?, ?,
      ?, ?, ?, ?, ?,
      ?, ?, ?, ?, ?,
      ?, ?, ?, ?, ?,
      ?, ?
    )
  `);

  for (const o of batch.work_order_observations || []) {
    const recordedDay = String(o.recorded_at_hour).slice(0, 10);
    const res = insertObs.run(
      o.obs_id,
      batch.install_id,
      batch.trust_tier,
      batch.equinox_version,
      hw.os_family,
      hw.gpu_model_norm,
      vramBucket,
      o.recorded_at_hour,
      recordedDay,
      o.engine_kind,
      o.backend,
      o.model_canonical,
      o.quantization,
      o.requested_by_provider,
      o.task_category,
      o.language_family,
      o.complexity_level,
      o.files_bucket,
      o.spec_chars_bucket,
      o.diff_lines_added,
      o.diff_lines_removed,
      o.verification_tier,
      o.verify_passed === null ? null : o.verify_passed ? 1 : 0,
      o.applied ? 1 : 0,
      o.first_pass_ok ? 1 : 0,
      o.rework_detected ? 1 : 0,
      o.rework_reason_code || null,
      o.failure_category || null,
      o.steps_taken,
      o.tool_errors,
      o.duration_ms,
      o.tokens_in,
      o.tokens_out,
      o.tok_per_sec,
      o.frontier_tokens_saved,
      o.net_roi_usd,
      o.quality_score,
      o.system_load_level,
      o.gpu_util_pct === null ? null : o.gpu_util_pct,
      o.ram_used_pct,
      o.cpu_load_pct,
      o.isolated_worktree ? 1 : 0,
      now
    );
    if (res.changes > 0) observationsInserted += 1;
    else observationsDeduped += 1;
  }

  // Upsert anonymous install record
  db.prepare(`
    INSERT INTO telemetry_installs (
      install_id, client_channel, trust_tier, os_family, os_version_bucket, arch,
      cpu_cores, cpu_vendor, ram_total_gb, gpu_vendor, gpu_model_norm, vram_total_gb,
      installed_backends_json, detected_clis_json, equinox_version,
      first_seen_at, last_seen_at, observations_total
    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
    ON CONFLICT(install_id) DO UPDATE SET
      client_channel = excluded.client_channel,
      trust_tier = excluded.trust_tier,
      os_family = excluded.os_family,
      os_version_bucket = excluded.os_version_bucket,
      arch = excluded.arch,
      cpu_cores = excluded.cpu_cores,
      cpu_vendor = excluded.cpu_vendor,
      ram_total_gb = excluded.ram_total_gb,
      gpu_vendor = excluded.gpu_vendor,
      gpu_model_norm = excluded.gpu_model_norm,
      vram_total_gb = excluded.vram_total_gb,
      installed_backends_json = excluded.installed_backends_json,
      detected_clis_json = excluded.detected_clis_json,
      equinox_version = excluded.equinox_version,
      last_seen_at = excluded.last_seen_at,
      observations_total = telemetry_installs.observations_total + excluded.observations_total
  `).run(
    batch.install_id,
    batch.client_channel,
    batch.trust_tier,
    hw.os_family,
    hw.os_version_bucket,
    hw.arch,
    hw.cpu_cores,
    hw.cpu_vendor,
    hw.ram_total_gb,
    hw.gpu_vendor,
    hw.gpu_model_norm,
    hw.vram_total_gb,
    JSON.stringify(hw.installed_backends || []),
    JSON.stringify(hw.detected_clis || []),
    batch.equinox_version,
    now,
    now,
    observationsInserted
  );

  // Upsert Frontier provider rollups
  let rollupsUpserted = 0;
  const upsertRollup = db.prepare(`
    INSERT INTO eqx_frontier_rollups (
      install_id, window_day, provider, model_canonical, trust_tier,
      sessions_count, tasks_count, avg_tokens_per_task,
      cache_hit_pct, tool_error_rate_pct, friction_rate_pct, quality_score, updated_at
    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
    ON CONFLICT(install_id, window_day, provider, model_canonical) DO UPDATE SET
      trust_tier = excluded.trust_tier,
      sessions_count = excluded.sessions_count,
      tasks_count = excluded.tasks_count,
      avg_tokens_per_task = excluded.avg_tokens_per_task,
      cache_hit_pct = excluded.cache_hit_pct,
      tool_error_rate_pct = excluded.tool_error_rate_pct,
      friction_rate_pct = excluded.friction_rate_pct,
      quality_score = excluded.quality_score,
      updated_at = excluded.updated_at
  `);
  for (const r of batch.frontier_provider_rollups || []) {
    upsertRollup.run(
      batch.install_id,
      r.window_day,
      r.provider,
      r.model_canonical,
      batch.trust_tier,
      r.sessions_count,
      r.tasks_count,
      r.avg_tokens_per_task,
      r.cache_hit_pct,
      r.tool_error_rate_pct,
      r.friction_rate_pct,
      r.quality_score,
      now
    );
    rollupsUpserted += 1;
  }

  let diagnosticsInserted = 0;
  if (batch.diagnostics) {
    const diagCount = db.prepare('SELECT COUNT(*) AS c FROM beta_diagnostic_reports').get().c;
    if (diagCount >= MAX_DIAGNOSTIC_REPORTS) {
      db.prepare(`
        DELETE FROM beta_diagnostic_reports WHERE id IN (
          SELECT id FROM beta_diagnostic_reports ORDER BY created_at ASC LIMIT 500
        )
      `).run();
    }
    const d = batch.diagnostics;
    const sp = d.system_pressure;
    const diagId = `diag_${crypto.randomBytes(6).toString('hex')}`;
    db.prepare(`
      INSERT INTO beta_diagnostic_reports (
        id, install_id, trust_tier, equinox_version, os_family, os_version_bucket,
        gpu_model_norm, vram_total_gb, ram_total_gb, trigger_kind,
        ram_free_gb_p50, ram_free_gb_min, ram_used_pct_p50, ram_used_pct_p95,
        cpu_load_pct_p50, cpu_load_pct_p95, vram_used_pct_p50, vram_used_pct_p95,
        equinox_rss_mb, uptime_secs,
        work_orders_total_24h, work_orders_succeeded_24h, work_orders_applied_24h, work_orders_failed_24h,
        work_order_sla_timeouts_24h, ram_guard_blocks_24h, wddm_vram_guard_blocks_24h,
        magnitude_evictions_24h, orphaned_work_orders_24h,
        scheduler_runs_ok_24h, scheduler_runs_failed_24h, scheduler_runs_skipped_24h,
        engine_lifecycle_events_24h, error_code_histogram_json, crash_fingerprints_json, created_at
      ) VALUES (
        ?, ?, ?, ?, ?, ?,
        ?, ?, ?, ?,
        ?, ?, ?, ?,
        ?, ?, ?, ?,
        ?, ?,
        ?, ?, ?, ?,
        ?, ?, ?,
        ?, ?,
        ?, ?, ?,
        ?, ?, ?, ?
      )
    `).run(
      diagId,
      batch.install_id,
      batch.trust_tier,
      batch.equinox_version,
      hw.os_family,
      hw.os_version_bucket,
      hw.gpu_model_norm,
      hw.vram_total_gb,
      hw.ram_total_gb,
      d.trigger_kind,
      sp.ram_free_gb_p50,
      sp.ram_free_gb_min,
      sp.ram_used_pct_p50,
      sp.ram_used_pct_p95,
      sp.cpu_load_pct_p50,
      sp.cpu_load_pct_p95,
      sp.vram_used_pct_p50 === null ? null : sp.vram_used_pct_p50,
      sp.vram_used_pct_p95 === null ? null : sp.vram_used_pct_p95,
      sp.equinox_rss_mb,
      sp.uptime_secs,
      d.work_orders_total_24h,
      d.work_orders_succeeded_24h,
      d.work_orders_applied_24h,
      d.work_orders_failed_24h,
      d.work_order_sla_timeouts_24h,
      d.ram_guard_blocks_24h,
      d.wddm_vram_guard_blocks_24h,
      d.magnitude_evictions_24h,
      d.orphaned_work_orders_24h,
      d.scheduler_runs_ok_24h,
      d.scheduler_runs_failed_24h,
      d.scheduler_runs_skipped_24h,
      d.engine_lifecycle_events_24h,
      JSON.stringify(d.error_code_histogram || {}),
      JSON.stringify(d.crash_fingerprints || []),
      now
    );
    diagnosticsInserted = 1;
  }

  return {
    observations_inserted: observationsInserted,
    observations_deduped: observationsDeduped,
    rollups_upserted: rollupsUpserted,
    diagnostics_inserted: diagnosticsInserted,
  };
}

/**
 * Stratified Empirical AI Benchmark Index (`eqx-bench/v1`) with:
 * - Daily per-install observation cap (anti-Sybil weighting: <= 50 obs/day/cell/install)
 * - Exact Wilson 95% confidence intervals
 * - Quorum tracking (`n >= 30 && distinct_installs >= 5`)
 * - Frontier provider comparison rollup
 */
export function queryEmpiricalBenchmarkIndex(db, filters = {}) {
  const where = [];
  const params = [];

  const eqFilter = (col, val) => {
    if (val && String(val).trim() && val !== 'all') {
      where.push(`${col} = ?`);
      params.push(String(val).trim());
    }
  };
  eqFilter('engine_kind', filters.engine_kind);
  eqFilter('backend', filters.backend);
  eqFilter('model_canonical', filters.model);
  eqFilter('task_category', filters.task_category);
  eqFilter('language_family', filters.language_family);
  eqFilter('verification_tier', filters.verification_tier);
  eqFilter('vram_bucket', filters.vram_bucket);
  eqFilter('os_family', filters.os_family);
  eqFilter('trust_tier', filters.trust_tier);
  if (filters.complexity_level !== undefined && filters.complexity_level !== '' && filters.complexity_level !== 'all') {
    const lv = Number(filters.complexity_level);
    if (Number.isInteger(lv) && lv >= 0 && lv <= 4) {
      where.push('complexity_level = ?');
      params.push(lv);
    }
  }
  if (filters.search && String(filters.search).trim()) {
    const q = `%${String(filters.search).trim().toLowerCase().slice(0, 64)}%`;
    where.push('(LOWER(model_canonical) LIKE ? OR LOWER(gpu_model_norm) LIKE ? OR LOWER(backend) LIKE ? OR LOWER(language_family) LIKE ?)');
    params.push(q, q, q, q);
  }

  const whereSql = where.length ? `WHERE ${where.join(' AND ')}` : '';
  const groupByStratified = filters.group_by === 'stratified';

  // Enforce daily per-install cap BEFORE aggregation so 1 power-user or bot never dominates the index.
  const rawRows = db
    .prepare(`
      WITH capped AS (
        SELECT *,
          ROW_NUMBER() OVER (
            PARTITION BY install_id, recorded_day, model_canonical, task_category, complexity_level
            ORDER BY created_at DESC, obs_id DESC
          ) AS daily_rn
        FROM eqx_bench_observations
        ${whereSql}
      )
      SELECT * FROM capped WHERE daily_rn <= ${DAILY_INSTALL_OBSERVATION_CAP}
    `)
    .all(...params);

  const groups = new Map();
  for (const r of rawRows) {
    const key = groupByStratified
      ? `${r.engine_kind}|${r.backend}|${r.model_canonical}|${r.quantization}|${r.vram_bucket}|${r.task_category}|${r.language_family}|${r.complexity_level}|${r.verification_tier}`
      : `${r.engine_kind}|${r.backend}|${r.model_canonical}|${r.quantization}|${r.vram_bucket}`;
    let g = groups.get(key);
    if (!g) {
      g = {
        engine_kind: r.engine_kind,
        backend: r.backend,
        model_canonical: r.model_canonical,
        quantization: r.quantization,
        vram_bucket: r.vram_bucket,
        task_category: groupByStratified ? r.task_category : 'all',
        language_family: groupByStratified ? r.language_family : 'all',
        complexity_level: groupByStratified ? r.complexity_level : null,
        verification_tier: groupByStratified ? r.verification_tier : 'mixed',
        installs: new Set(),
        n: 0,
        verified_total: 0,
        first_pass_ok: 0,
        applied: 0,
        rework: 0,
        durations: [],
        tps: [],
        roi_sum: 0,
        quality_sum: 0,
        saved_tokens_sum: 0,
        verify_tiers: {},
        categories: {},
      };
      groups.set(key, g);
    }
    g.installs.add(r.install_id);
    g.n += 1;
    if (r.verify_passed !== null) g.verified_total += 1;
    if (r.first_pass_ok) g.first_pass_ok += 1;
    if (r.applied) g.applied += 1;
    if (r.rework_detected) g.rework += 1;
    if (r.duration_ms > 0) g.durations.push(r.duration_ms);
    if (r.tok_per_sec > 0) g.tps.push(r.tok_per_sec);
    g.roi_sum += Number(r.net_roi_usd || 0);
    g.quality_sum += Number(r.quality_score || 0);
    g.saved_tokens_sum += Number(r.frontier_tokens_saved || 0);
    g.verify_tiers[r.verification_tier] = (g.verify_tiers[r.verification_tier] || 0) + 1;
    g.categories[r.task_category] = (g.categories[r.task_category] || 0) + 1;
  }

  const includeLowN = filters.include_low_n === true || filters.include_low_n === '1' || filters.include_low_n === 'true';
  const rows = [];
  for (const g of groups.values()) {
    const distinctInstalls = g.installs.size;
    const quorumMet = g.n >= QUORUM_MIN_OBSERVATIONS && distinctInstalls >= QUORUM_MIN_INSTALLS;
    if (!includeLowN && !quorumMet) continue;
    const fp = wilsonInterval95(g.first_pass_ok, g.n);
    const app = wilsonInterval95(g.applied, g.n);
    const strongVerifyCount = (g.verify_tiers.unit_test_suite || 0) + (g.verify_tiers.compiler_typecheck || 0);
    rows.push({
      engine_kind: g.engine_kind,
      backend: g.backend,
      model_canonical: g.model_canonical,
      quantization: g.quantization,
      vram_bucket: g.vram_bucket,
      task_category: g.task_category,
      language_family: g.language_family,
      complexity_level: g.complexity_level,
      verification_tier: g.verification_tier,
      n_observations: g.n,
      n_distinct_installs: distinctInstalls,
      quorum_met: quorumMet,
      first_pass_verified_rate: fp.rate,
      first_pass_ci95_low: fp.ci95_low,
      first_pass_ci95_high: fp.ci95_high,
      applied_rate: app.rate,
      applied_ci95_low: app.ci95_low,
      applied_ci95_high: app.ci95_high,
      rework_rate: Number(((g.rework / g.n) * 100).toFixed(1)),
      strong_verification_pct: Number(((strongVerifyCount / g.n) * 100).toFixed(1)),
      avg_net_roi_usd: Number((g.roi_sum / g.n).toFixed(4)),
      avg_quality_score: Number((g.quality_sum / g.n).toFixed(1)),
      median_duration_ms: Math.round(medianNumeric(g.durations)),
      median_tok_per_sec: Number(medianNumeric(g.tps).toFixed(1)),
      total_frontier_tokens_saved: g.saved_tokens_sum,
    });
  }

  // Sort by lower bound of Wilson CI (conservative empirical ranking!), then sample size
  rows.sort((a, b) => {
    if (a.quorum_met !== b.quorum_met) return a.quorum_met ? -1 : 1;
    if (b.first_pass_ci95_low !== a.first_pass_ci95_low) return b.first_pass_ci95_low - a.first_pass_ci95_low;
    if (b.first_pass_verified_rate !== a.first_pass_verified_rate) return b.first_pass_verified_rate - a.first_pass_verified_rate;
    return b.n_observations - a.n_observations;
  });

  // Frontier provider rollups aggregated across installs
  const frontierProviders = db
    .prepare(`
      SELECT
        provider,
        model_canonical,
        COUNT(DISTINCT install_id) AS n_distinct_installs,
        SUM(sessions_count) AS total_sessions,
        SUM(tasks_count) AS total_tasks,
        ROUND(AVG(avg_tokens_per_task)) AS avg_tokens_per_task,
        ROUND(AVG(cache_hit_pct), 1) AS avg_cache_hit_pct,
        ROUND(AVG(tool_error_rate_pct), 1) AS avg_tool_error_rate_pct,
        ROUND(AVG(friction_rate_pct), 1) AS avg_friction_rate_pct,
        ROUND(AVG(quality_score), 1) AS avg_quality_score
      FROM eqx_frontier_rollups
      GROUP BY provider, model_canonical
      ORDER BY total_tasks DESC
      LIMIT 30
    `)
    .all();

  const globalStats = db
    .prepare(`
      SELECT
        (SELECT COUNT(*) FROM eqx_bench_observations) AS total_observations,
        (SELECT COUNT(DISTINCT install_id) FROM telemetry_installs) AS unique_installs,
        (SELECT COUNT(DISTINCT model_canonical) FROM eqx_bench_observations) AS unique_models,
        (SELECT COUNT(DISTINCT gpu_model_norm) FROM telemetry_installs) AS unique_gpus
    `)
    .get();

  return {
    schema_version: 'eqx-bench/v1',
    methodology: {
      quorum_min_observations: QUORUM_MIN_OBSERVATIONS,
      quorum_min_installs: QUORUM_MIN_INSTALLS,
      daily_install_cap: DAILY_INSTALL_OBSERVATION_CAP,
      ci_method: 'wilson_score_95',
      ranking_metric: 'first_pass_ci95_low',
      scratch_excluded: true,
    },
    summary: {
      total_observations: globalStats.total_observations || 0,
      unique_installs: globalStats.unique_installs || 0,
      unique_models: globalStats.unique_models || 0,
      unique_gpus: globalStats.unique_gpus || 0,
      verified_rows: rows.filter((r) => r.quorum_met).length,
      total_rows_returned: rows.length,
    },
    rows,
    frontier_providers: frontierProviders,
  };
}

export function queryBetaDiagnosticsAdmin(db) {
  const cutoff7d = new Date(Date.now() - 7 * 86_400 * 1000).toISOString();
  const hardwareMatrix = db
    .prepare(`
      SELECT
        os_family,
        gpu_model_norm,
        ROUND(vram_total_gb, 1) AS vram_total_gb,
        COUNT(*) AS installs,
        SUM(observations_total) AS observations
      FROM telemetry_installs
      GROUP BY os_family, gpu_model_norm, ROUND(vram_total_gb, 1)
      ORDER BY installs DESC, observations DESC
      LIMIT 50
    `)
    .all();

  const recentReports = db
    .prepare(`
      SELECT * FROM beta_diagnostic_reports
      WHERE created_at >= ?
      ORDER BY created_at DESC
      LIMIT 200
    `)
    .all(cutoff7d);

  const errorHistogram = {};
  const crashes = [];
  let ramGuardBlocks = 0;
  let vramGuardBlocks = 0;
  let slaTimeouts = 0;
  let evictions = 0;
  let schedOk = 0;
  let schedFail = 0;
  let schedSkip = 0;
  for (const r of recentReports) {
    ramGuardBlocks += r.ram_guard_blocks_24h || 0;
    vramGuardBlocks += r.wddm_vram_guard_blocks_24h || 0;
    slaTimeouts += r.work_order_sla_timeouts_24h || 0;
    evictions += r.magnitude_evictions_24h || 0;
    schedOk += r.scheduler_runs_ok_24h || 0;
    schedFail += r.scheduler_runs_failed_24h || 0;
    schedSkip += r.scheduler_runs_skipped_24h || 0;
    try {
      const hist = JSON.parse(r.error_code_histogram_json || '{}');
      for (const [k, v] of Object.entries(hist)) {
        errorHistogram[k] = (errorHistogram[k] || 0) + Number(v || 0);
      }
    } catch {}
    try {
      const fps = JSON.parse(r.crash_fingerprints_json || '[]');
      for (const fp of fps) {
        if (crashes.length < 30) {
          crashes.push({
            equinox_version: fp.equinox_version,
            file_line: fp.file_line,
            recorded_at_hour: fp.recorded_at_hour,
            os_family: r.os_family,
          });
        }
      }
    } catch {}
  }

  return {
    window_days: 7,
    reports_count_7d: recentReports.length,
    unique_installs_total: db.prepare('SELECT COUNT(*) AS c FROM telemetry_installs').get().c,
    guards_and_runtime_7d: {
      ram_guard_blocks: ramGuardBlocks,
      wddm_vram_guard_blocks: vramGuardBlocks,
      work_order_sla_timeouts: slaTimeouts,
      magnitude_evictions: evictions,
      scheduler_runs_ok: schedOk,
      scheduler_runs_failed: schedFail,
      scheduler_runs_skipped: schedSkip,
    },
    error_code_histogram_7d: errorHistogram,
    crash_fingerprints_7d: crashes,
    hardware_matrix: hardwareMatrix,
  };
}
