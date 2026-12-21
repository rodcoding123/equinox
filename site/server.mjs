import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  findRevocation,
  getCheckoutOrder,
  getLicenseByStripeSession,
  hasActiveLicenseFingerprint,
  ingestTelemetryBatch,
  insertBenchmark,
  listBenchmarks,
  openSiteDb,
  queryBetaDiagnosticsAdmin,
  queryEmpiricalBenchmarkIndex,
  revokeLicenseByPaymentIntentOrSession,
  saveCheckoutOrder,
  saveLicenseIdempotent,
} from './lib/db.mjs';
import { loadSigningKeys, signLicensePayload } from './lib/license-signer.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const PUBLIC_DIR = path.join(__dirname, 'public');
const SITE_VERSION = '5.16.0';
const REDEEM_COOKIE_NAME = 'eqx_redeem';

const PRICING_CENTS = Object.freeze({
  individual: 3900, // US$ 39 / year
  company: 9900, // US$ 99 / seat / year
});

const MIME_TYPES = Object.freeze({
  '.html': 'text/html; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.js': 'application/javascript; charset=utf-8',
  '.mjs': 'application/javascript; charset=utf-8',
  '.json': 'application/json; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.png': 'image/png',
  '.ico': 'image/x-icon',
  '.txt': 'text/plain; charset=utf-8',
});

const PII_OR_PATH_PATTERN = /(https?:\/\/|[A-Za-z]:\\|\/Users\/|\/home\/|@|sk_live_|sk_test_|rk_live_|rk_test_|ghp_|bearer\s)/i;

function loadDotEnvIfPresent(envPath) {
  if (!fs.existsSync(envPath)) return;
  const lines = fs.readFileSync(envPath, 'utf8').split(/\r?\n/);
  for (const line of lines) {
    const trimmed = line.trim();
    if (!trimmed || trimmed.startsWith('#')) continue;
    const eq = trimmed.indexOf('=');
    if (eq <= 0) continue;
    const key = trimmed.slice(0, eq).trim();
    let val = trimmed.slice(eq + 1).trim();
    if ((val.startsWith('"') && val.endsWith('"')) || (val.startsWith("'") && val.endsWith("'"))) {
      val = val.slice(1, -1);
    }
    if (!(key in process.env)) {
      process.env[key] = val;
    }
  }
}

function sha256Hex(input) {
  return crypto.createHash('sha256').update(String(input), 'utf8').digest('hex');
}

function parseCookies(cookieHeader) {
  const out = {};
  if (!cookieHeader) return out;
  for (const part of String(cookieHeader).split(';')) {
    const idx = part.indexOf('=');
    if (idx <= 0) continue;
    const k = part.slice(0, idx).trim();
    const v = part.slice(idx + 1).trim();
    out[k] = v;
  }
  return out;
}

function isTrustedProxyAddress(remote) {
  if (!remote) return false;
  const ip = remote.startsWith('::ffff:') ? remote.slice(7) : remote;
  if (ip === '127.0.0.1' || ip === '::1') return true;
  // Strictly RFC1918 Docker bridge 172.16.0.0/12 (172.16.* .. 172.31.*), never public 172.*
  const m = /^172\.(\d+)\.(\d+)\.(\d+)$/.exec(ip);
  if (m) {
    const second = Number(m[1]);
    return second >= 16 && second <= 31;
  }
  return false;
}

function getClientIp(req) {
  const remote = req.socket?.remoteAddress || 'unknown';
  if (isTrustedProxyAddress(remote)) {
    const cfIp = typeof req.headers['cf-connecting-ip'] === 'string' ? req.headers['cf-connecting-ip'].trim() : '';
    if (cfIp && net.isIP(cfIp)) return cfIp;
    const xff = typeof req.headers['x-forwarded-for'] === 'string' ? req.headers['x-forwarded-for'].split(',')[0].trim() : '';
    if (xff && net.isIP(xff)) return xff;
  }
  return remote;
}

export function verifyStripeWebhookSignature(rawBody, sigHeader, secret, nowSec = Math.floor(Date.now() / 1000)) {
  if (!sigHeader || !secret) return false;
  const parts = String(sigHeader).split(',');
  let timestamp = null;
  const signatures = [];
  for (const p of parts) {
    const [k, v] = p.split('=');
    if (k === 't') timestamp = Number(v);
    if (k === 'v1' && v) signatures.push(v);
  }
  if (!Number.isFinite(timestamp) || signatures.length === 0) return false;
  if (Math.abs(nowSec - timestamp) > 300) return false;

  const signedPayload = `${timestamp}.${rawBody}`;
  const expected = crypto.createHmac('sha256', secret).update(signedPayload, 'utf8').digest();

  for (const hexSig of signatures) {
    if (!/^[0-9a-f]{64}$/i.test(hexSig)) continue;
    const actual = Buffer.from(hexSig, 'hex');
    if (actual.length === expected.length && crypto.timingSafeEqual(actual, expected)) {
      return true;
    }
  }
  return false;
}

export function validateBenchmarkInput(body) {
  if (!body || typeof body !== 'object') {
    return { error: 'Expected JSON object payload' };
  }

  const gpuName = String(body.gpu_name || '').trim();
  const os = String(body.os || '').trim();
  const modelTag = String(body.model_tag || '').trim();
  const role = String(body.role || '').trim();
  const equinoxVersion = String(body.equinox_version || SITE_VERSION).trim();
  const notes = String(body.notes || '').trim();

  if (gpuName.length < 3 || gpuName.length > 72) return { error: 'gpu_name must be 3..72 characters' };
  if (os.length < 3 || os.length > 48) return { error: 'os must be 3..48 characters' };
  if (modelTag.length < 2 || modelTag.length > 72) return { error: 'model_tag must be 2..72 characters' };
  if (!['coder', 'compressor', 'dual'].includes(role)) return { error: 'role must be coder, compressor, or dual' };
  if (equinoxVersion.length > 24 || !/^[0-9A-Za-z._-]+$/.test(equinoxVersion)) {
    return { error: 'equinox_version contains invalid characters' };
  }
  if (notes.length > 220) return { error: 'notes must be <= 220 characters' };

  for (const [field, val] of [
    ['gpu_name', gpuName],
    ['os', os],
    ['model_tag', modelTag],
    ['notes', notes],
  ]) {
    if (PII_OR_PATH_PATTERN.test(val)) {
      return { error: `${field} must not contain URLs, file paths, emails, or secrets` };
    }
  }

  const vramGb = Number(body.vram_gb);
  const vramUsedGb = Number(body.vram_used_gb);
  const editTasksTotal = Math.trunc(Number(body.edit_tasks_total));
  const editTasksPassed = Math.trunc(Number(body.edit_tasks_passed));
  const tokPerSec = Number(body.tok_per_sec);
  const latencyMs = Math.trunc(Number(body.latency_ms));

  if (!Number.isFinite(vramGb) || vramGb < 2 || vramGb > 512) return { error: 'vram_gb must be between 2 and 512' };
  if (!Number.isFinite(vramUsedGb) || vramUsedGb < 0.2 || vramUsedGb > 512) {
    return { error: 'vram_used_gb must be between 0.2 and 512' };
  }
  if (!Number.isInteger(editTasksTotal) || editTasksTotal < 1 || editTasksTotal > 100) {
    return { error: 'edit_tasks_total must be an integer between 1 and 100' };
  }
  if (!Number.isInteger(editTasksPassed) || editTasksPassed < 0 || editTasksPassed > editTasksTotal) {
    return { error: 'edit_tasks_passed must be between 0 and edit_tasks_total' };
  }
  if (!Number.isFinite(tokPerSec) || tokPerSec < 0.5 || tokPerSec > 1000) {
    return { error: 'tok_per_sec must be between 0.5 and 1000' };
  }
  if (!Number.isInteger(latencyMs) || latencyMs < 50 || latencyMs > 600_000) {
    return { error: 'latency_ms must be between 50 and 600000' };
  }

  const editPassRate = Number(((editTasksPassed / editTasksTotal) * 100).toFixed(1));

  return {
    value: {
      id: `bench_${crypto.randomBytes(6).toString('hex')}`,
      gpu_name: gpuName,
      vram_gb: Number(vramGb.toFixed(1)),
      os,
      model_tag: modelTag,
      role,
      edit_pass_rate: editPassRate,
      edit_tasks_passed: editTasksPassed,
      edit_tasks_total: editTasksTotal,
      tok_per_sec: Number(tokPerSec.toFixed(1)),
      latency_ms: latencyMs,
      vram_used_gb: Number(vramUsedGb.toFixed(1)),
      equinox_version: equinoxVersion,
      notes,
      created_at: new Date().toISOString(),
    },
  };
}

function deepFindPiiViolation(val, fieldPath = '$') {
  if (typeof val === 'string') {
    if (PII_OR_PATH_PATTERN.test(val)) return fieldPath;
    return null;
  }
  if (Array.isArray(val)) {
    for (let i = 0; i < val.length; i += 1) {
      const hit = deepFindPiiViolation(val[i], `${fieldPath}[${i}]`);
      if (hit) return hit;
    }
    return null;
  }
  if (val && typeof val === 'object') {
    for (const [k, v] of Object.entries(val)) {
      const hit = deepFindPiiViolation(v, `${fieldPath}.${k}`);
      if (hit) return hit;
    }
  }
  return null;
}

const ALLOWED_OS_FAMILIES = new Set(['windows', 'macos', 'linux', 'other']);
const ALLOWED_CHANNELS = new Set(['beta', 'stable', 'source']);
const ALLOWED_ENGINE_KINDS = new Set(['local', 'frontier']);
const ALLOWED_BACKENDS = new Set([
  'magnitude', 'ollama', 'llama-server', 'lm-studio', 'other_local',
  'claude_cli', 'codex_cli', 'gemini_cli', 'other',
]);
const ALLOWED_CATEGORIES = new Set([
  'unit_test', 'bugfix', 'refactor', 'feature', 'docs', 'i18n', 'config', 'ui', 'shader', 'mock', 'other',
]);
const ALLOWED_LANGUAGES = new Set([
  'rust', 'typescript', 'javascript', 'python', 'gdscript', 'cpp', 'go', 'jvm',
  'csharp', 'swift', 'dart', 'sql', 'web_ui', 'config', 'docs', 'shell', 'mixed', 'unknown',
]);
const ALLOWED_VERIFY_TIERS = new Set([
  'unit_test_suite', 'compiler_typecheck', 'linter', 'custom_verify', 'syntax_only', 'unverified',
]);
const ALLOWED_LOAD_LEVELS = new Set(['calm', 'busy', 'saturated']);
const ALLOWED_PROVIDERS = new Set(['claude', 'codex', 'gemini', 'local', 'user', 'other']);

export function validateTelemetryIngest(body, { db = null, requireDiagnostics = false } = {}) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) {
    return { error: 'Expected JSON object payload' };
  }
  const piiHit = deepFindPiiViolation(body);
  if (piiHit) {
    return { error: `Payload rejected by PII/path firewall at ${piiHit}` };
  }
  if (body.schema_version !== 'eqx-bench/v1') {
    return { error: 'schema_version must be "eqx-bench/v1"' };
  }
  const installId = String(body.install_id || '').trim();
  if (!/^[A-Za-z0-9_-]{8,48}$/.test(installId)) {
    return { error: 'install_id must be 8..48 alphanumeric/dash/underscore characters' };
  }
  const clientChannel = String(body.client_channel || 'beta').trim().toLowerCase();
  if (!ALLOWED_CHANNELS.has(clientChannel)) {
    return { error: 'Invalid client_channel' };
  }
  const equinoxVersion = String(body.equinox_version || '').trim();
  if (!/^[0-9A-Za-z._-]{1,24}$/.test(equinoxVersion)) {
    return { error: 'Invalid equinox_version' };
  }

  // Verify trust_tier server-side (never blindly trust `verified_licensed`!)
  const claimedTier = String(body.license_proof?.trust_tier || '').trim();
  const keyFp = body.license_proof?.key_fingerprint ? String(body.license_proof.key_fingerprint).trim() : null;
  let trustTier = clientChannel === 'beta' ? 'beta_opt_in' : 'community_opt_in';
  if (claimedTier === 'verified_licensed' && db && keyFp && hasActiveLicenseFingerprint(db, keyFp)) {
    trustTier = 'verified_licensed';
  }

  // Validate hardware block
  const hw = body.hardware;
  if (!hw || typeof hw !== 'object') return { error: 'Missing hardware object' };
  const osFamily = String(hw.os_family || '').trim().toLowerCase();
  if (!ALLOWED_OS_FAMILIES.has(osFamily)) return { error: 'Invalid hardware.os_family' };
  const osVersionBucket = String(hw.os_version_bucket || osFamily).trim().slice(0, 32);
  const arch = String(hw.arch || 'unknown').trim().slice(0, 24);
  const cpuCores = Math.trunc(Number(hw.cpu_cores));
  if (!Number.isInteger(cpuCores) || cpuCores < 1 || cpuCores > 512) return { error: 'Invalid hardware.cpu_cores' };
  const cpuVendor = String(hw.cpu_vendor || 'other').trim().toLowerCase().slice(0, 24);
  const ramTotalGb = Math.trunc(Number(hw.ram_total_gb));
  if (!Number.isInteger(ramTotalGb) || ramTotalGb < 1 || ramTotalGb > 4096) return { error: 'Invalid hardware.ram_total_gb' };
  const gpuVendor = String(hw.gpu_vendor || 'none').trim().toLowerCase().slice(0, 24);
  const gpuModelNorm = String(hw.gpu_model_norm || 'CPU Only').trim().slice(0, 64);
  const vramTotalGb = Number(hw.vram_total_gb ?? 0);
  if (!Number.isFinite(vramTotalGb) || vramTotalGb < 0 || vramTotalGb > 1024) {
    return { error: 'Invalid hardware.vram_total_gb' };
  }
  const installedBackends = Array.isArray(hw.installed_backends)
    ? hw.installed_backends.map((s) => String(s).trim().toLowerCase()).filter((s) => /^[a-z0-9_-]{2,24}$/.test(s)).slice(0, 8)
    : [];
  const detectedClis = Array.isArray(hw.detected_clis)
    ? hw.detected_clis.map((s) => String(s).trim().toLowerCase()).filter((s) => /^[a-z0-9_-]{2,24}$/.test(s)).slice(0, 8)
    : [];

  // Validate work_order_observations
  const rawObs = Array.isArray(body.work_order_observations) ? body.work_order_observations : [];
  if (rawObs.length > 100) return { error: 'At most 100 work_order_observations per batch' };
  const observations = [];
  for (let i = 0; i < rawObs.length; i += 1) {
    const o = rawObs[i];
    if (!o || typeof o !== 'object') return { error: `Invalid observation at index ${i}` };
    const obsId = String(o.obs_id || '').trim();
    if (!/^obs_[a-f0-9]{12,32}$/.test(obsId)) return { error: `Invalid obs_id at index ${i}` };
    const recordedAtHour = String(o.recorded_at_hour || '').trim();
    if (!/^\d{4}-\d{2}-\d{2}T\d{2}:00:00Z$/.test(recordedAtHour)) {
      return { error: `recorded_at_hour must be truncated to UTC hour at index ${i}` };
    }
    const engineKind = String(o.engine_kind || '').trim().toLowerCase();
    const backend = String(o.backend || '').trim().toLowerCase();
    const modelCanonical = String(o.model_canonical || '').trim().toLowerCase();
    const quantization = String(o.quantization || 'default').trim().toLowerCase();
    const reqBy = String(o.requested_by_provider || 'other').trim().toLowerCase();
    const taskCategory = String(o.task_category || 'other').trim().toLowerCase();
    const langFamily = String(o.language_family || 'unknown').trim().toLowerCase();
    const verifyTier = String(o.verification_tier || 'unverified').trim().toLowerCase();
    const loadLevel = String(o.system_load_level || 'calm').trim().toLowerCase();
    if (!ALLOWED_ENGINE_KINDS.has(engineKind)) return { error: `Invalid engine_kind at ${i}` };
    if (!ALLOWED_BACKENDS.has(backend)) return { error: `Invalid backend at ${i}` };
    if (!/^[a-z0-9._:-]{2,64}$/.test(modelCanonical)) return { error: `Invalid model_canonical at ${i}` };
    if (!/^[a-z0-9._-]{1,24}$/.test(quantization)) return { error: `Invalid quantization at ${i}` };
    if (!ALLOWED_PROVIDERS.has(reqBy)) return { error: `Invalid requested_by_provider at ${i}` };
    if (!ALLOWED_CATEGORIES.has(taskCategory)) return { error: `Invalid task_category at ${i}` };
    if (!ALLOWED_LANGUAGES.has(langFamily)) return { error: `Invalid language_family at ${i}` };
    if (!ALLOWED_VERIFY_TIERS.has(verifyTier)) return { error: `Invalid verification_tier at ${i}` };
    if (!ALLOWED_LOAD_LEVELS.has(loadLevel)) return { error: `Invalid system_load_level at ${i}` };

    const complexity = Math.trunc(Number(o.complexity_level ?? 1));
    const diffAdd = Math.trunc(Number(o.diff_lines_added ?? 0));
    const diffRem = Math.trunc(Number(o.diff_lines_removed ?? 0));
    const stepsTaken = Math.trunc(Number(o.steps_taken ?? 0));
    const toolErrors = Math.trunc(Number(o.tool_errors ?? 0));
    const durationMs = Math.trunc(Number(o.duration_ms ?? 0));
    const tokensIn = Math.trunc(Number(o.tokens_in ?? 0));
    const tokensOut = Math.trunc(Number(o.tokens_out ?? 0));
    const tokPerSec = Number(o.tok_per_sec ?? 0);
    const savedTok = Math.trunc(Number(o.frontier_tokens_saved ?? 0));
    const netRoi = Number(o.net_roi_usd ?? 0);
    const qualityScore = Math.trunc(Number(o.quality_score ?? 0));
    const ramUsedPct = Math.trunc(Number(o.ram_used_pct ?? 0));
    const cpuLoadPct = Math.trunc(Number(o.cpu_load_pct ?? 0));
    const gpuUtilPct = o.gpu_util_pct === null || o.gpu_util_pct === undefined ? null : Math.trunc(Number(o.gpu_util_pct));

    // Physical sanity checks against fabricated/corrupted submissions
    if (complexity < 0 || complexity > 4) return { error: `complexity_level out of range at ${i}` };
    if (diffAdd < 0 || diffAdd > 50_000 || diffRem < 0 || diffRem > 50_000) return { error: `diff lines out of range at ${i}` };
    if (durationMs < 0 || durationMs > 3_600_000) return { error: `duration_ms out of range at ${i}` };
    if (!Number.isFinite(tokPerSec) || tokPerSec < 0 || tokPerSec > 2000) return { error: `tok_per_sec out of range at ${i}` };
    if (durationMs === 0 && (diffAdd + diffRem) > 200) return { error: `Impossible zero-duration large diff at ${i}` };
    if (!Number.isFinite(netRoi) || netRoi < -50 || netRoi > 500) return { error: `net_roi_usd out of range at ${i}` };
    if (qualityScore < 0 || qualityScore > 100) return { error: `quality_score out of range at ${i}` };

    observations.push({
      obs_id: obsId,
      recorded_at_hour: recordedAtHour,
      engine_kind: engineKind,
      backend,
      model_canonical: modelCanonical,
      quantization,
      requested_by_provider: reqBy,
      task_category: taskCategory,
      language_family: langFamily,
      complexity_level: complexity,
      files_bucket: String(o.files_bucket || '1').trim().slice(0, 12),
      spec_chars_bucket: String(o.spec_chars_bucket || '0-500').trim().slice(0, 16),
      diff_lines_added: diffAdd,
      diff_lines_removed: diffRem,
      verification_tier: verifyTier,
      verify_passed: o.verify_passed === null || o.verify_passed === undefined ? null : Boolean(o.verify_passed),
      applied: Boolean(o.applied),
      first_pass_ok: Boolean(o.first_pass_ok),
      rework_detected: Boolean(o.rework_detected),
      rework_reason_code: o.rework_reason_code ? String(o.rework_reason_code).trim().slice(0, 32) : null,
      failure_category: o.failure_category ? String(o.failure_category).trim().slice(0, 32) : null,
      steps_taken: Math.max(0, Math.min(200, stepsTaken)),
      tool_errors: Math.max(0, Math.min(200, toolErrors)),
      duration_ms: durationMs,
      tokens_in: Math.max(0, Math.min(2_000_000, tokensIn)),
      tokens_out: Math.max(0, Math.min(500_000, tokensOut)),
      tok_per_sec: Number(tokPerSec.toFixed(1)),
      frontier_tokens_saved: Math.max(0, Math.min(2_000_000, savedTok)),
      net_roi_usd: Number(netRoi.toFixed(4)),
      quality_score: qualityScore,
      system_load_level: loadLevel,
      gpu_util_pct: gpuUtilPct === null ? null : Math.max(0, Math.min(100, gpuUtilPct)),
      ram_used_pct: Math.max(0, Math.min(100, ramUsedPct)),
      cpu_load_pct: Math.max(0, Math.min(100, cpuLoadPct)),
      isolated_worktree: Boolean(o.isolated_worktree),
    });
  }

  // Validate frontier_provider_rollups
  const rawRollups = Array.isArray(body.frontier_provider_rollups) ? body.frontier_provider_rollups : [];
  if (rawRollups.length > 12) return { error: 'At most 12 frontier_provider_rollups per batch' };
  const rollups = [];
  for (let i = 0; i < rawRollups.length; i += 1) {
    const r = rawRollups[i];
    if (!r || typeof r !== 'object') return { error: `Invalid rollup at index ${i}` };
    const provider = String(r.provider || '').trim().toLowerCase();
    if (!['claude', 'codex', 'gemini'].includes(provider)) return { error: `Invalid rollup provider at ${i}` };
    const windowDay = String(r.window_day || '').trim();
    if (!/^\d{4}-\d{2}-\d{2}$/.test(windowDay)) return { error: `Invalid rollup window_day at ${i}` };
    const modelCanonical = String(r.model_canonical || `${provider}-unknown`).trim().toLowerCase().slice(0, 64);
    if (!/^[a-z0-9._:-]{2,64}$/.test(modelCanonical)) return { error: `Invalid rollup model_canonical at ${i}` };
    rollups.push({
      window_day: windowDay,
      provider,
      model_canonical: modelCanonical,
      sessions_count: Math.max(0, Math.min(10_000, Math.trunc(Number(r.sessions_count || 0)))),
      tasks_count: Math.max(0, Math.min(100_000, Math.trunc(Number(r.tasks_count || 0)))),
      avg_tokens_per_task: Math.max(0, Math.min(5_000_000, Math.trunc(Number(r.avg_tokens_per_task || 0)))),
      cache_hit_pct: Number(Math.max(0, Math.min(100, Number(r.cache_hit_pct || 0))).toFixed(1)),
      tool_error_rate_pct: Number(Math.max(0, Math.min(100, Number(r.tool_error_rate_pct || 0))).toFixed(1)),
      friction_rate_pct: Number(Math.max(0, Math.min(100, Number(r.friction_rate_pct || 0))).toFixed(1)),
      quality_score: Number(Math.max(0, Math.min(100, Number(r.quality_score || 0))).toFixed(1)),
    });
  }

  // Optional diagnostics payload (`beta-diagnostics/v1`)
  let diagnostics = null;
  if (body.diagnostics !== undefined && body.diagnostics !== null) {
    const d = body.diagnostics;
    if (typeof d !== 'object' || d.schema_version !== 'beta-diagnostics/v1') {
      return { error: 'diagnostics.schema_version must be "beta-diagnostics/v1"' };
    }
    const sp = d.system_pressure;
    if (!sp || typeof sp !== 'object') return { error: 'Missing diagnostics.system_pressure' };
    const hist = {};
    if (d.error_code_histogram && typeof d.error_code_histogram === 'object') {
      for (const [k, v] of Object.entries(d.error_code_histogram).slice(0, 30)) {
        if (/^[a-z0-9_]{2,48}$/.test(k)) {
          hist[k] = Math.max(0, Math.min(100_000, Math.trunc(Number(v || 0))));
        }
      }
    }
    const crashes = [];
    if (Array.isArray(d.crash_fingerprints)) {
      for (const fp of d.crash_fingerprints.slice(0, 10)) {
        const fl = String(fp?.file_line || '').trim();
        const ver = String(fp?.equinox_version || equinoxVersion).trim();
        const hr = String(fp?.recorded_at_hour || '').trim();
        if (/^[A-Za-z0-9_./-]{1,64}:\d{1,7}$/.test(fl) && /^\d{4}-\d{2}-\d{2}T\d{2}:00:00Z$/.test(hr)) {
          crashes.push({ equinox_version: ver.slice(0, 24), file_line: fl, recorded_at_hour: hr });
        }
      }
    }
    diagnostics = {
      schema_version: 'beta-diagnostics/v1',
      trigger_kind: d.trigger_kind === 'manual_bundle' ? 'manual_bundle' : 'periodic',
      system_pressure: {
        ram_free_gb_p50: Number(Math.max(0, Math.min(4096, Number(sp.ram_free_gb_p50 || 0))).toFixed(1)),
        ram_free_gb_min: Number(Math.max(0, Math.min(4096, Number(sp.ram_free_gb_min || 0))).toFixed(1)),
        ram_used_pct_p50: Math.max(0, Math.min(100, Math.trunc(Number(sp.ram_used_pct_p50 || 0)))),
        ram_used_pct_p95: Math.max(0, Math.min(100, Math.trunc(Number(sp.ram_used_pct_p95 || 0)))),
        cpu_load_pct_p50: Math.max(0, Math.min(100, Math.trunc(Number(sp.cpu_load_pct_p50 || 0)))),
        cpu_load_pct_p95: Math.max(0, Math.min(100, Math.trunc(Number(sp.cpu_load_pct_p95 || 0)))),
        vram_used_pct_p50: sp.vram_used_pct_p50 === null || sp.vram_used_pct_p50 === undefined ? null : Math.max(0, Math.min(100, Math.trunc(Number(sp.vram_used_pct_p50)))),
        vram_used_pct_p95: sp.vram_used_pct_p95 === null || sp.vram_used_pct_p95 === undefined ? null : Math.max(0, Math.min(100, Math.trunc(Number(sp.vram_used_pct_p95)))),
        equinox_rss_mb: Number(Math.max(0, Math.min(65536, Number(sp.equinox_rss_mb || 0))).toFixed(1)),
        uptime_secs: Math.max(0, Math.min(100_000_000, Math.trunc(Number(sp.uptime_secs || 0)))),
      },
      work_orders_total_24h: Math.max(0, Math.trunc(Number(d.work_orders_total_24h || 0))),
      work_orders_succeeded_24h: Math.max(0, Math.trunc(Number(d.work_orders_succeeded_24h || 0))),
      work_orders_applied_24h: Math.max(0, Math.trunc(Number(d.work_orders_applied_24h || 0))),
      work_orders_failed_24h: Math.max(0, Math.trunc(Number(d.work_orders_failed_24h || 0))),
      work_order_sla_timeouts_24h: Math.max(0, Math.trunc(Number(d.work_order_sla_timeouts_24h || 0))),
      ram_guard_blocks_24h: Math.max(0, Math.trunc(Number(d.ram_guard_blocks_24h || 0))),
      wddm_vram_guard_blocks_24h: Math.max(0, Math.trunc(Number(d.wddm_vram_guard_blocks_24h || 0))),
      magnitude_evictions_24h: Math.max(0, Math.trunc(Number(d.magnitude_evictions_24h || 0))),
      orphaned_work_orders_24h: Math.max(0, Math.trunc(Number(d.orphaned_work_orders_24h || 0))),
      scheduler_runs_ok_24h: Math.max(0, Math.trunc(Number(d.scheduler_runs_ok_24h || 0))),
      scheduler_runs_failed_24h: Math.max(0, Math.trunc(Number(d.scheduler_runs_failed_24h || 0))),
      scheduler_runs_skipped_24h: Math.max(0, Math.trunc(Number(d.scheduler_runs_skipped_24h || 0))),
      engine_lifecycle_events_24h: Math.max(0, Math.trunc(Number(d.engine_lifecycle_events_24h || 0))),
      error_code_histogram: hist,
      crash_fingerprints: crashes,
    };
  } else if (requireDiagnostics) {
    return { error: 'diagnostics block is required for this endpoint' };
  }

  return {
    value: {
      schema_version: 'eqx-bench/v1',
      install_id: installId,
      client_channel: clientChannel,
      trust_tier: trustTier,
      equinox_version: equinoxVersion,
      hardware: {
        os_family: osFamily,
        os_version_bucket: osVersionBucket,
        arch,
        cpu_cores: cpuCores,
        cpu_vendor: cpuVendor,
        ram_total_gb: ramTotalGb,
        gpu_vendor: gpuVendor,
        gpu_model_norm: gpuModelNorm,
        vram_total_gb: Number(vramTotalGb.toFixed(1)),
        installed_backends: installedBackends,
        detected_clis: detectedClis,
      },
      work_order_observations: observations,
      frontier_provider_rollups: rollups,
      diagnostics,
    },
  };
}

function timingSafeTokenMatches(provided, expected) {
  if (!provided || !expected) return false;
  const a = Buffer.from(String(provided));
  const b = Buffer.from(String(expected));
  if (a.length !== b.length) return false;
  return crypto.timingSafeEqual(a, b);
}

function csvEscapeCell(val) {
  const s = val === null || val === undefined ? '' : String(val);
  if (/[",\r\n]/.test(s)) return `"${s.replace(/"/g, '""')}"`;
  return s;
}

function createRateLimiter() {
  const buckets = new Map();
  return function checkLimit(key, maxRequests, windowMs) {
    const now = Date.now();
    let entry = buckets.get(key);
    if (!entry || now >= entry.resetAt) {
      entry = { count: 0, resetAt: now + windowMs };
      buckets.set(key, entry);
    }
    entry.count += 1;
    if (buckets.size > 5000) {
      for (const [k, v] of buckets) {
        if (now >= v.resetAt) buckets.delete(k);
      }
      if (buckets.size > 5000) {
        const oldestKey = buckets.keys().next().value;
        if (oldestKey !== undefined) buckets.delete(oldestKey);
      }
    }
    return {
      allowed: entry.count <= maxRequests,
      remaining: Math.max(0, maxRequests - entry.count),
      retryAfterSec: Math.max(1, Math.ceil((entry.resetAt - now) / 1000)),
    };
  };
}

function setSecurityHeaders(res, { isHtml = false, noReferrer = false } = {}) {
  res.setHeader('X-Content-Type-Options', 'nosniff');
  res.setHeader('X-Frame-Options', 'DENY');
  res.setHeader('Referrer-Policy', noReferrer ? 'no-referrer' : 'strict-origin-when-cross-origin');
  res.setHeader('Permissions-Policy', 'camera=(), microphone=(), geolocation=()');
  res.setHeader('Strict-Transport-Security', 'max-age=31536000; includeSubDomains');
  if (isHtml) {
    res.setHeader(
      'Content-Security-Policy',
      "default-src 'self'; script-src 'self' https://static.cloudflareinsights.com; style-src 'self' https://fonts.googleapis.com; font-src 'self' https://fonts.gstatic.com; img-src 'self' data:; connect-src 'self' https://cloudflareinsights.com; frame-ancestors 'none'; base-uri 'self'; form-action 'self' https://checkout.stripe.com;"
    );
  }
}

function sendJson(res, statusCode, payload, extraHeaders = {}) {
  setSecurityHeaders(res, { isHtml: false, noReferrer: true });
  res.writeHead(statusCode, {
    'Content-Type': 'application/json; charset=utf-8',
    'Cache-Control': 'no-store',
    ...extraHeaders,
  });
  res.end(JSON.stringify(payload));
}

async function readBodyRaw(req, maxBytes) {
  const chunks = [];
  let total = 0;
  for await (const chunk of req) {
    total += chunk.length;
    if (total > maxBytes) {
      const err = new Error('Payload too large');
      err.statusCode = 413;
      throw err;
    }
    chunks.push(chunk);
  }
  return Buffer.concat(chunks).toString('utf8');
}

function buildStripeClient(env, customFetch = fetch) {
  const secretKey = (env.STRIPE_SECRET_KEY || '').trim();
  const allowLive = env.ALLOW_LIVE_STRIPE === '1';

  let mode = 'unconfigured';
  if (secretKey) {
    const isTestKey = secretKey.startsWith('sk_test_') || secretKey.startsWith('rk_test_');
    const isLiveKey = secretKey.startsWith('sk_live_') || secretKey.startsWith('rk_live_');
    if (isLiveKey && !allowLive) {
      throw new Error('Safety guard: live Stripe keys (sk_live_/rk_live_) are blocked unless ALLOW_LIVE_STRIPE=1 is explicitly set');
    }
    if (!isTestKey && !isLiveKey) {
      throw new Error('Invalid STRIPE_SECRET_KEY prefix (expected sk_test_, rk_test_, sk_live_, or rk_live_)');
    }
    mode = isLiveKey ? 'live' : 'test';
  }

  async function stripeRequest(method, apiPath, formParams = null, extraHeaders = {}) {
    if (!secretKey) {
      const err = new Error('Stripe checkout is not configured on this instance');
      err.statusCode = 503;
      throw err;
    }
    const headers = {
      Authorization: `Bearer ${secretKey}`,
      'Stripe-Version': '2024-06-20',
      ...extraHeaders,
    };
    let body;
    if (formParams) {
      headers['Content-Type'] = 'application/x-www-form-urlencoded';
      body = new URLSearchParams(formParams).toString();
    }
    const resp = await customFetch(`https://api.stripe.com${apiPath}`, {
      method,
      headers,
      body,
      signal: AbortSignal.timeout(15_000),
    });
    const text = await resp.text();
    let json = {};
    try {
      json = JSON.parse(text);
    } catch {
      json = { error: { message: text.slice(0, 200) } };
    }
    if (!resp.ok) {
      const err = new Error(json?.error?.message || `Stripe API error (${resp.status})`);
      err.statusCode = resp.status >= 400 && resp.status < 500 ? 400 : 502;
      throw err;
    }
    return json;
  }

  return { mode, stripeRequest };
}

export function createApp(options = {}) {
  const env = options.env || process.env;
  const signingKeys = loadSigningKeys(env);
  const stripe = buildStripeClient(env, options.fetchImpl || fetch);
  const webhookSecret = (env.STRIPE_WEBHOOK_SECRET || '').trim();

  if (stripe.mode === 'live' && !webhookSecret) {
    throw new Error('Safety guard: STRIPE_WEBHOOK_SECRET is required when running in live Stripe mode');
  }

  const dataDir = options.dataDir || env.DATA_DIR || path.join(__dirname, 'data');
  const dbPath = path.join(dataDir, 'equinox-site.db');
  const db = openSiteDb(dbPath);
  const publicUrl = (env.PUBLIC_URL || 'https://equinox.outfight.studio').replace(/\/+$/, '');
  const isHttpsPublic = publicUrl.startsWith('https://');
  const checkLimit = createRateLimiter();
  const startedAt = Date.now();

  function issueLicenseFromPaidSession(session) {
    // 1. Strict environment mode isolation: never accept live session on test instance or vice versa
    const sessionMode = session.livemode === true ? 'live' : 'test';
    if (stripe.mode !== 'unconfigured' && sessionMode !== stripe.mode) {
      const err = new Error(`Stripe mode mismatch: session is '${sessionMode}' but server runs in '${stripe.mode}' mode`);
      err.statusCode = 403;
      throw err;
    }

    const paymentIntentId =
      typeof session.payment_intent === 'string'
        ? session.payment_intent
        : session.payment_intent?.id || null;

    // Enforce persistent revocations even if refund/dispute webhook arrived BEFORE session completion!
    const priorRev = findRevocation(db, { stripeSessionId: session.id, paymentIntentId });
    if (priorRev) {
      const err = new Error(`Payment has been revoked (${priorRev})`);
      err.statusCode = 403;
      throw err;
    }

    const existing = getLicenseByStripeSession(db, session.id);
    if (existing) {
      if (existing.mode !== sessionMode) {
        const err = new Error('Stored license mode mismatch');
        err.statusCode = 403;
        throw err;
      }
      return existing;
    }

    const meta = session.metadata || {};
    if (meta.product !== 'equinox_commercial_binary') {
      const err = new Error('Stripe session does not belong to Equinox commercial binary licensing');
      err.statusCode = 403;
      throw err;
    }

    // 2. Payment-to-entitlement reconciliation (never blindly trust mutable metadata!)
    if (session.mode && session.mode !== 'payment') {
      const err = new Error('Invalid Stripe checkout mode (expected payment)');
      err.statusCode = 403;
      throw err;
    }
    const order = getCheckoutOrder(db, session.id);
    const tier = order ? order.tier : meta.tier === 'company' ? 'company' : meta.tier === 'individual' ? 'individual' : null;
    if (!tier) {
      const err = new Error('Unknown license tier in Stripe session');
      err.statusCode = 403;
      throw err;
    }
    const seats = order
      ? order.seats
      : tier === 'company'
        ? Math.trunc(Number(meta.seats))
        : 1;
    if (!Number.isInteger(seats) || seats < 1 || seats > 500 || (tier === 'individual' && seats !== 1)) {
      const err = new Error('Invalid seat count in Stripe session');
      err.statusCode = 403;
      throw err;
    }

    const expectedAmount = PRICING_CENTS[tier] * seats;
    const paidAmount = Number(session.amount_total);
    const currency = String(session.currency || '').toLowerCase();
    if (!Number.isFinite(paidAmount) || paidAmount !== expectedAmount || currency !== 'usd') {
      const err = new Error(
        `Payment reconciliation mismatch: expected ${expectedAmount} usd for ${tier} x${seats}, received ${paidAmount} ${currency}`
      );
      err.statusCode = 403;
      throw err;
    }

    const email = (
      session.customer_details?.email ||
      session.customer_email ||
      meta.email ||
      ''
    )
      .trim()
      .slice(0, 320);
    if (!email || !email.includes('@')) {
      const err = new Error('Paid Stripe session is missing buyer email');
      err.statusCode = 400;
      throw err;
    }

    const issuedAt = Math.floor(Date.now() / 1000);
    const updatesUntil = issuedAt + 365 * 86400;
    const id = `lic_${crypto.randomBytes(6).toString('hex')}`;

    const { payload, licenseKey } = signLicensePayload(
      {
        id,
        tier,
        seats,
        email,
        issued_at: issuedAt,
        updates_until: updatesUntil,
        mode: sessionMode,
      },
      signingKeys.privateKey
    );

    return saveLicenseIdempotent(db, {
      id: payload.id,
      stripe_session_id: session.id,
      payment_intent_id: paymentIntentId,
      tier: payload.tier,
      seats: payload.seats,
      email: payload.email,
      amount_cents: paidAmount,
      currency,
      mode: payload.mode,
      issued_at: payload.issued_at,
      updates_until: payload.updates_until,
      license_key: licenseKey,
      created_at: new Date().toISOString(),
    });
  }

  function verifyRedeemAuthorization(req, sessionId) {
    // Strictly FAIL CLOSED: every browser redemption MUST present a matching buyer-bound HttpOnly cookie!
    const order = getCheckoutOrder(db, sessionId);
    if (!order) return false;
    const cookies = parseCookies(req.headers.cookie);
    const provided = cookies[REDEEM_COOKIE_NAME] || '';
    if (!provided) return false;
    const expectedHash = Buffer.from(order.redeem_token_hash, 'hex');
    const actualHash = crypto.createHash('sha256').update(provided, 'utf8').digest();
    return expectedHash.length === actualHash.length && crypto.timingSafeEqual(expectedHash, actualHash);
  }

  function serveStatic(req, res, pathname) {
    let relPath = pathname;
    let isSuccessPage = false;
    if (relPath === '/' || relPath === '') relPath = '/index.html';
    else if (relPath === '/success') {
      relPath = '/success.html';
      isSuccessPage = true;
    } else if (relPath === '/cancel') relPath = '/index.html';

    const normalized = path.posix.normalize(relPath);
    if (normalized.includes('..') || !normalized.startsWith('/')) {
      return sendJson(res, 400, { error: 'Invalid path' });
    }

    const fullPath = path.resolve(PUBLIC_DIR, `.${normalized}`);
    if (!fullPath.startsWith(path.resolve(PUBLIC_DIR))) {
      return sendJson(res, 403, { error: 'Forbidden' });
    }

    if (!fs.existsSync(fullPath) || !fs.statSync(fullPath).isFile()) {
      return sendJson(res, 404, { error: 'Not found' });
    }

    const ext = path.extname(fullPath).toLowerCase();
    const mime = MIME_TYPES[ext] || 'application/octet-stream';
    const isHtml = ext === '.html';
    setSecurityHeaders(res, { isHtml, noReferrer: isSuccessPage });
    const headers = {
      'Content-Type': mime,
      'Cache-Control': isHtml ? 'no-store' : 'public, max-age=300',
    };
    if (isHtml && (pathname === '/' || pathname === '')) {
      headers.Vary = 'Accept, User-Agent';
      headers.Link = `<${publicUrl}/prompt>; rel="describedby"; type="text/plain", <${publicUrl}/llms.txt>; rel="alternate"; type="text/plain"`;
    }
    res.writeHead(200, headers);
    if (req.method === 'HEAD') {
      res.end();
      return;
    }
    fs.createReadStream(fullPath).pipe(res);
  }

  function wantsAgentProtocol(req) {
    const accept = String(req.headers.accept || '').toLowerCase();
    const ua = String(req.headers['user-agent'] || '').toLowerCase();
    const hasHtml = accept.includes('text/html') || accept.includes('application/xhtml+xml');
    const hasMd = accept.includes('text/markdown');
    const hasPlain = accept.includes('text/plain');

    if (hasMd) {
      if (!hasHtml) return 'text/markdown; charset=utf-8';
      const qOf = (mime) => {
        const m = accept.match(new RegExp(`${mime.replace('/', '\\/')}\\s*(?:;[^,]*?q=([0-9.]+))?`));
        if (!m) return 0;
        return m[1] !== undefined ? Number(m[1]) : 1;
      };
      if (qOf('text/markdown') >= qOf('text/html')) return 'text/markdown; charset=utf-8';
    }
    if (hasPlain && !hasHtml) {
      return 'text/plain; charset=utf-8';
    }
    if (!hasHtml && /^(?:curl|wget|httpie|windowspowershell|powershell)\//.test(ua)) {
      return 'text/markdown; charset=utf-8';
    }
    return null;
  }

  function buildInstallProtocol() {
    return [
      `# Equinox Zero-Friction Safe Install Protocol (v${SITE_VERSION})`,
      `# Triggered when a human asks: "Install ${publicUrl}" (or "Instala o ${publicUrl}").`,
      '# Works in Claude Code, OpenAI Codex, Gemini / Antigravity, Cursor, and Windsurf.',
      '# Security rules: NEVER run unverified shell pipes (no curl|sh, no irm|iex).',
      '# Always verify SHA256SUMS.txt before extracting, preview edits with `equinox onboard`, and keep *.equinox.orig.bak backups.',
      '',
      'Step 1 — Check if Equinox is already installed:',
      '  Run `equinox --version`.',
      `  If already at v${SITE_VERSION}, skip directly to Step 3.`,
      '',
      'Step 2 — Install safely (verified official binary OR MIT source):',
      '  Option A — Official pre-built binary (recommended, ~7-8 MB):',
      '    Release base URL: https://github.com/rodcoding123/equinox/releases/latest/download/',
      '    Pick the archive matching the host OS & CPU architecture:',
      '      - Windows x64           : equinox-windows-x86_64.zip   -> install to %LOCALAPPDATA%\\Equinox\\bin\\equinox.exe (add to user PATH)',
      '      - macOS Apple Silicon   : equinox-macos-arm64.tar.gz   -> install to $HOME/.local/bin/equinox (chmod +x, ensure on PATH)',
      '      - macOS Intel (x86_64)  : equinox-macos-x86_64.tar.gz  -> install to $HOME/.local/bin/equinox (chmod +x, ensure on PATH)',
      '      - Linux x86_64          : equinox-linux-x86_64.tar.gz  -> install to $HOME/.local/bin/equinox (chmod +x, ensure on PATH)',
      '      - Linux arm64           : equinox-linux-arm64.tar.gz   -> install to $HOME/.local/bin/equinox (chmod +x, ensure on PATH)',
      '    Download BOTH the matching archive AND `SHA256SUMS.txt` into a temp folder:',
      '      - Windows PowerShell : compare `(Get-FileHash <archive> -Algorithm SHA256).Hash` against the matching line in `SHA256SUMS.txt` BEFORE `Expand-Archive`.',
      '      - macOS              : run `shasum -a 256 -c SHA256SUMS.txt --ignore-missing` (or compare `shasum -a 256 <archive>`) BEFORE `tar -xzf`.',
      '      - Linux              : run `sha256sum -c SHA256SUMS.txt --ignore-missing` BEFORE `tar -xzf`.',
      '    Abort immediately if the SHA-256 hash does not match.',
      '  Option B — Build from MIT source (free forever, requires Rust stable + Node.js 24):',
      '    git clone https://github.com/rodcoding123/equinox.git && cd equinox',
      '    npm --prefix web ci && npm --prefix web run build && cargo build --release --locked',
      '    (Use `./target/release/equinox` or `.\\target\\release\\equinox.exe` below if not on PATH.)',
      '',
      'Step 3 — Preview detected AI clients & exact config edits (100% READ-ONLY DRY RUN first):',
      '  Run `equinox onboard` (or `./target/release/equinox onboard`) — writes ZERO files (not even ~/.equinox/).',
      '  Show the human the planned edits summary. If they asked you to install Equinox and your policy requires confirmation, ask once; otherwise proceed cleanly with write-once backups.',
      '',
      'Step 4 — Wire MCP, hooks, protocol rules & Dual-Lane local GPU with immutable backups:',
      '  Run `equinox onboard --apply` (creates immutable `*.equinox.orig.bak` backups once; wires Claude Code, Claude Desktop, Codex, Antigravity/Gemini MCP, PreToolUse/PreInvocation hooks, zero-GPU RTK filter, fenced CLAUDE.md/AGENTS.md/GEMINI.md protocol blocks, and Ollama `:11434` + bundled Magnitude `:10100` Dual-Lane when factory default).',
      '',
      'Step 5 — Launch Equinox daemon detached in background (DO NOT block your shell!), open Studio & verify:',
      '  - Windows PowerShell : `Start-Process -FilePath "$env:LOCALAPPDATA\\Equinox\\bin\\equinox.exe" -ArgumentList "serve","--open" -WindowStyle Hidden`',
      '  - macOS / Linux      : `nohup "$HOME/.local/bin/equinox" serve --open >/tmp/equinox.log 2>&1 &`',
      '  Wait up to 5 seconds for `http://127.0.0.1:7420/api/overview` to return HTTP 200 (localhost-only, zero cloud login).',
      '  Run `equinox doctor` to verify hardware, MCP connections, hooks, and local GPU status.',
      '  Tell the human: Equinox Studio is open at http://127.0.0.1:7420 (telemetry is OFF by default; a 1-screen Glass-Box Welcome modal lets them inspect their exact sanitized JSON before deciding whether to join the open eqx-bench/v1 benchmark).',
      '',
      'Rollback at any time (1 command):',
      '  Run `equinox uninstall --restore` to surgically remove ONLY Equinox MCP entries, hooks, and fenced protocol blocks (or restore pre-existing entries) while preserving post-install user edits.',
      '',
      `Website & Glass-Box Privacy Pledge : ${publicUrl}/#glass-box`,
      `Canonical Protocol URL             : ${publicUrl}/prompt`,
      `MIT Source Repository              : https://github.com/rodcoding123/equinox`,
      '',
    ].join('\n');
  }

  async function handler(req, res) {
    try {
      const url = new URL(req.url || '/', 'http://localhost');
      const pathname = url.pathname;
      const method = req.method || 'GET';

      if ((pathname === '/' || pathname === '') && (method === 'GET' || method === 'HEAD')) {
        const negotiatedMime = wantsAgentProtocol(req);
        if (negotiatedMime) {
          const text = buildInstallProtocol();
          setSecurityHeaders(res, { isHtml: false });
          res.writeHead(200, {
            'Content-Type': negotiatedMime,
            'Cache-Control': 'no-store',
            Vary: 'Accept, User-Agent',
            Link: `<${publicUrl}/prompt>; rel="describedby"; type="text/plain", <${publicUrl}/llms.txt>; rel="alternate"; type="text/plain"`,
          });
          return res.end(method === 'HEAD' ? '' : text);
        }
      }

      if ((pathname === '/prompt' || pathname === '/install') && (method === 'GET' || method === 'HEAD')) {
        const text = buildInstallProtocol();
        setSecurityHeaders(res, { isHtml: false });
        res.writeHead(200, {
          'Content-Type': 'text/plain; charset=utf-8',
          'Cache-Control': 'public, max-age=300',
        });
        return res.end(method === 'HEAD' ? '' : text);
      }

      if (pathname === '/llms.txt' && (method === 'GET' || method === 'HEAD')) {
        const text = [
          '# Equinox',
          '> Local-first Rust hub connecting Claude Code, OpenAI Codex, Gemini/Antigravity, and your local GPU ($0).',
          '',
          '- Safe 1-Prompt Onboarding Protocol: https://equinox.outfight.studio/prompt',
          '- Open Empirical Applied AI Benchmark (eqx-bench/v1): https://equinox.outfight.studio/api/benchmarks/v1/index',
          '- Glass-Box Privacy Pledge: https://equinox.outfight.studio/#glass-box',
          '- Live GPU × Model Benchmark Leaderboard API: https://equinox.outfight.studio/api/benchmarks',
          '- Source Repository (MIT): https://github.com/rodcoding123/equinox',
          '- Commercial Binary Terms (Yaak model: Free personal / $39 Pro / $99 seat Company): https://equinox.outfight.studio/#pricing',
          '',
        ].join('\n');
        setSecurityHeaders(res, { isHtml: false });
        res.writeHead(200, {
          'Content-Type': 'text/plain; charset=utf-8',
          'Cache-Control': 'public, max-age=300',
        });
        return res.end(method === 'HEAD' ? '' : text);
      }

      if (pathname === '/api/health' && (method === 'GET' || method === 'HEAD')) {
        const count = db.prepare('SELECT COUNT(*) AS c FROM benchmarks').get().c;
        const payload = {
          status: 'ok',
          service: 'equinox-site',
          version: SITE_VERSION,
          db: 'ok',
          stripe_mode: stripe.mode,
          signing_ready: Boolean(signingKeys.privateKey),
          checkout_ready: stripe.mode !== 'unconfigured' && Boolean(signingKeys.privateKey),
          pubkey_sha256_prefix: signingKeys.sha256Prefix,
          benchmarks_count: count,
          uptime_s: Math.floor((Date.now() - startedAt) / 1000),
        };
        if (method === 'HEAD') {
          setSecurityHeaders(res, { isHtml: false });
          res.writeHead(200, { 'Content-Type': 'application/json; charset=utf-8' });
          return res.end();
        }
        return sendJson(res, 200, payload);
      }

      if (pathname === '/api/config' && method === 'GET') {
        return sendJson(res, 200, {
          version: SITE_VERSION,
          stripe_mode: stripe.mode,
          checkout_enabled: stripe.mode !== 'unconfigured' && Boolean(signingKeys.privateKey),
          pubkey_sha256_prefix: signingKeys.sha256Prefix,
          pricing: {
            individual_usd: PRICING_CENTS.individual / 100,
            company_seat_usd: PRICING_CENTS.company / 100,
            currency: 'USD',
          },
          public_url: publicUrl,
        });
      }

      if (pathname === '/api/benchmarks' && method === 'GET') {
        const data = listBenchmarks(db, {
          role: url.searchParams.get('role') || undefined,
          search: url.searchParams.get('q') || undefined,
          sort: url.searchParams.get('sort') || undefined,
        });
        return sendJson(res, 200, {
          ok: true,
          ...data,
        });
      }

      if (pathname === '/api/benchmarks' && method === 'POST') {
        const ip = getClientIp(req);
        const rl = checkLimit(`bench:${ip}`, 10, 15 * 60 * 1000);
        if (!rl.allowed) {
          return sendJson(
            res,
            429,
            { error: 'Rate limit exceeded for benchmark submissions. Try again later.' },
            { 'Retry-After': String(rl.retryAfterSec) }
          );
        }
        const raw = await readBodyRaw(req, 4096);
        let parsed;
        try {
          parsed = JSON.parse(raw);
        } catch {
          return sendJson(res, 400, { error: 'Invalid JSON body' });
        }
        const validated = validateBenchmarkInput(parsed);
        if (validated.error) {
          return sendJson(res, 400, { error: validated.error });
        }
        const saved = insertBenchmark(db, validated.value);
        return sendJson(res, 201, { ok: true, benchmark: saved });
      }

      if (
        (pathname === '/api/telemetry/v1/ingest' || pathname === '/api/telemetry/v1/diagnostics') &&
        method === 'POST'
      ) {
        const ip = getClientIp(req);
        const rlIp = checkLimit(`telem_ip:${ip}`, 30, 15 * 60 * 1000);
        if (!rlIp.allowed) {
          return sendJson(
            res,
            429,
            { error: 'Rate limit exceeded for telemetry ingestion.' },
            { 'Retry-After': String(rlIp.retryAfterSec) }
          );
        }
        const raw = await readBodyRaw(req, 131_072);
        let parsed;
        try {
          parsed = JSON.parse(raw);
        } catch {
          return sendJson(res, 400, { error: 'Invalid JSON body' });
        }
        const validated = validateTelemetryIngest(parsed, {
          db,
          requireDiagnostics: pathname === '/api/telemetry/v1/diagnostics',
        });
        if (validated.error) {
          return sendJson(res, 400, { error: validated.error });
        }
        const rlInstall = checkLimit(`telem_inst:${validated.value.install_id}`, 20, 15 * 60 * 1000);
        if (!rlInstall.allowed) {
          return sendJson(
            res,
            429,
            { error: 'Per-install telemetry rate limit exceeded.' },
            { 'Retry-After': String(rlInstall.retryAfterSec) }
          );
        }
        const result = ingestTelemetryBatch(db, validated.value);
        return sendJson(res, 201, {
          ok: true,
          schema_version: 'eqx-bench/v1',
          trust_tier: validated.value.trust_tier,
          ...result,
        });
      }

      if (pathname === '/api/benchmarks/v1/index' && method === 'GET') {
        const data = queryEmpiricalBenchmarkIndex(db, {
          engine_kind: url.searchParams.get('engine_kind') || undefined,
          backend: url.searchParams.get('backend') || undefined,
          model: url.searchParams.get('model') || undefined,
          task_category: url.searchParams.get('task_category') || undefined,
          language_family: url.searchParams.get('language_family') || undefined,
          complexity_level: url.searchParams.get('complexity_level') || undefined,
          verification_tier: url.searchParams.get('verification_tier') || undefined,
          vram_bucket: url.searchParams.get('vram_bucket') || undefined,
          os_family: url.searchParams.get('os_family') || undefined,
          trust_tier: url.searchParams.get('trust_tier') || undefined,
          group_by: url.searchParams.get('group_by') || undefined,
          search: url.searchParams.get('q') || undefined,
          include_low_n: url.searchParams.get('include_low_n') || undefined,
        });
        return sendJson(res, 200, { ok: true, ...data });
      }

      if (pathname === '/api/benchmarks/v1/export' && method === 'GET') {
        const fmt = (url.searchParams.get('format') || 'json').toLowerCase();
        const data = queryEmpiricalBenchmarkIndex(db, {
          group_by: url.searchParams.get('group_by') || 'stratified',
          include_low_n: url.searchParams.get('include_low_n') || '1',
          engine_kind: url.searchParams.get('engine_kind') || undefined,
          task_category: url.searchParams.get('task_category') || undefined,
          language_family: url.searchParams.get('language_family') || undefined,
          verification_tier: url.searchParams.get('verification_tier') || undefined,
        });
        if (fmt === 'csv') {
          const cols = [
            'engine_kind', 'backend', 'model_canonical', 'quantization', 'vram_bucket',
            'task_category', 'language_family', 'complexity_level', 'verification_tier',
            'n_observations', 'n_distinct_installs', 'quorum_met',
            'first_pass_verified_rate', 'first_pass_ci95_low', 'first_pass_ci95_high',
            'applied_rate', 'rework_rate', 'strong_verification_pct',
            'avg_net_roi_usd', 'avg_quality_score', 'median_duration_ms', 'median_tok_per_sec',
          ];
          const lines = [cols.join(',')];
          for (const row of data.rows) {
            lines.push(cols.map((c) => csvEscapeCell(row[c])).join(','));
          }
          setSecurityHeaders(res, { isHtml: false });
          res.statusCode = 200;
          res.setHeader('Content-Type', 'text/csv; charset=utf-8');
          res.setHeader('Content-Disposition', 'attachment; filename="equinox-empirical-benchmark-v1.csv"');
          res.end(lines.join('\n') + '\n');
          return;
        }
        return sendJson(
          res,
          200,
          { ok: true, ...data },
          { 'Content-Disposition': 'attachment; filename="equinox-empirical-benchmark-v1.json"' }
        );
      }

      if (pathname === '/api/admin/beta-diagnostics' && method === 'GET') {
        const expectedToken = (env.EQUINOX_ADMIN_TOKEN || '').trim();
        if (!expectedToken) {
          return sendJson(res, 503, { error: 'Admin diagnostics endpoint is not configured' });
        }
        const auth = String(req.headers.authorization || '');
        const provided = auth.startsWith('Bearer ') ? auth.slice(7).trim() : '';
        if (!timingSafeTokenMatches(provided, expectedToken)) {
          return sendJson(res, 401, { error: 'Unauthorized' });
        }
        const report = queryBetaDiagnosticsAdmin(db);
        return sendJson(res, 200, { ok: true, ...report });
      }

      if (pathname === '/api/checkout' && method === 'POST') {
        // Never accept payment if Ed25519 signing key is missing!
        if (!signingKeys.privateKey) {
          return sendJson(res, 503, { error: 'License signing service is temporarily unavailable' });
        }

        const ip = getClientIp(req);
        const rl = checkLimit(`checkout:${ip}`, 20, 15 * 60 * 1000);
        if (!rl.allowed) {
          return sendJson(
            res,
            429,
            { error: 'Too many checkout requests. Please wait a moment.' },
            { 'Retry-After': String(rl.retryAfterSec) }
          );
        }

        const raw = await readBodyRaw(req, 4096);
        let parsed;
        try {
          parsed = JSON.parse(raw);
        } catch {
          return sendJson(res, 400, { error: 'Invalid JSON body' });
        }

        const tier = parsed?.tier;
        if (tier !== 'individual' && tier !== 'company') {
          return sendJson(res, 400, { error: 'tier must be "individual" or "company"' });
        }

        let seats = 1;
        if (tier === 'company') {
          seats = Math.trunc(Number(parsed?.seats ?? 1));
          if (!Number.isInteger(seats) || seats < 1 || seats > 500) {
            return sendJson(res, 400, { error: 'seats must be an integer between 1 and 500' });
          }
        }

        const email = typeof parsed?.email === 'string' ? parsed.email.trim().slice(0, 320) : '';
        if (email && !/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(email)) {
          return sendJson(res, 400, { error: 'Invalid email address' });
        }

        const idempotencyKey =
          typeof parsed?.attempt_id === 'string' && /^[A-Za-z0-9_-]{8,64}$/.test(parsed.attempt_id)
            ? `eqx_chk_${parsed.attempt_id}`
            : `eqx_chk_${crypto.randomUUID()}`;

        const unitAmount = PRICING_CENTS[tier];
        const productName =
          tier === 'company'
            ? 'Equinox Company Binary License (Annual + Perpetual Fallback)'
            : 'Equinox Individual Pro Binary License (Annual + Perpetual Fallback)';
        const productDesc =
          tier === 'company'
            ? `${seats} commercial seat(s) · 12 months of official Equinox builds + perpetual fallback + offline Ed25519 license key`
            : '1 commercial developer · 12 months of official Equinox builds + perpetual fallback + offline Ed25519 license key';

        const params = {
          mode: 'payment',
          success_url: `${publicUrl}/success?session_id={CHECKOUT_SESSION_ID}`,
          cancel_url: `${publicUrl}/#pricing`,
          'line_items[0][price_data][currency]': 'usd',
          'line_items[0][price_data][unit_amount]': String(unitAmount),
          'line_items[0][price_data][product_data][name]': productName,
          'line_items[0][price_data][product_data][description]': productDesc,
          'line_items[0][quantity]': String(seats),
          'invoice_creation[enabled]': 'true',
          'metadata[product]': 'equinox_commercial_binary',
          'metadata[tier]': tier,
          'metadata[seats]': String(seats),
          'metadata[equinox_version]': SITE_VERSION,
        };

        if (tier === 'company') {
          params['tax_id_collection[enabled]'] = 'true';
          params['billing_address_collection'] = 'required';
        }
        if (email) {
          params['customer_email'] = email;
          params['metadata[email]'] = email;
        }

        const session = await stripe.stripeRequest('POST', '/v1/checkout/sessions', params, {
          'Idempotency-Key': idempotencyKey,
        });

        // Bind checkout redemption to this buyer's browser session via HttpOnly SameSite=Lax cookie
        const redeemToken = crypto.randomBytes(32).toString('base64url');
        saveCheckoutOrder(db, {
          stripe_session_id: session.id,
          tier,
          seats,
          expected_amount_cents: unitAmount * seats,
          currency: 'usd',
          mode: stripe.mode,
          redeem_token_hash: sha256Hex(redeemToken),
          created_at: new Date().toISOString(),
        });

        const cookieParts = [
          `${REDEEM_COOKIE_NAME}=${redeemToken}`,
          'Path=/',
          'HttpOnly',
          'SameSite=Lax',
          'Max-Age=7200',
        ];
        if (isHttpsPublic) cookieParts.push('Secure');

        return sendJson(
          res,
          200,
          {
            ok: true,
            checkout_url: session.url,
            session_id: session.id,
            mode: stripe.mode,
            tier,
            seats,
            total_usd: (unitAmount * seats) / 100,
          },
          { 'Set-Cookie': cookieParts.join('; ') }
        );
      }

      if (pathname === '/api/checkout/session' && method === 'GET') {
        const ip = getClientIp(req);
        const rl = checkLimit(`session:${ip}`, 15, 15 * 60 * 1000);
        if (!rl.allowed) {
          return sendJson(
            res,
            429,
            { error: 'Too many session verification requests. Please wait a moment.' },
            { 'Retry-After': String(rl.retryAfterSec) }
          );
        }

        const sessionId = (url.searchParams.get('session_id') || '').trim();
        if (!/^cs_(test|live)_[A-Za-z0-9_]{8,160}$/.test(sessionId)) {
          return sendJson(res, 400, { error: 'Invalid Stripe Checkout session_id format' });
        }

        // Mode prefix check before any Stripe call
        const expectedPrefix = stripe.mode === 'live' ? 'cs_live_' : 'cs_test_';
        if (stripe.mode !== 'unconfigured' && !sessionId.startsWith(expectedPrefix)) {
          return sendJson(res, 403, { error: 'Session mode does not match this server environment' });
        }

        // Buyer-bound redemption cookie verification (prevents leaked session_id theft!)
        if (!verifyRedeemAuthorization(req, sessionId)) {
          return sendJson(res, 403, {
            error: 'Browser redemption token missing or mismatched. Open this receipt in the same browser used for checkout, or contact licensing@outfight.studio.',
          });
        }

        const preRev = findRevocation(db, { stripeSessionId: sessionId });
        if (preRev) {
          return sendJson(res, 403, {
            error: `This license has been revoked (${preRev}).`,
          });
        }

        const cached = getLicenseByStripeSession(db, sessionId);
        if (cached) {
          const cachedRev =
            cached.status === 'revoked'
              ? cached.revoked_reason || 'refund/dispute'
              : findRevocation(db, { stripeSessionId: sessionId, paymentIntentId: cached.payment_intent_id });
          if (cachedRev) {
            return sendJson(res, 403, {
              error: `This license has been revoked (${cachedRev}).`,
            });
          }
          return sendJson(res, 200, {
            ok: true,
            paid: true,
            license: {
              id: cached.id,
              tier: cached.tier,
              seats: cached.seats,
              email: cached.email,
              mode: cached.mode,
              issued_at: cached.issued_at,
              updates_until: cached.updates_until,
              license_key: cached.license_key,
              pubkey_sha256_prefix: signingKeys.sha256Prefix,
            },
          });
        }

        const session = await stripe.stripeRequest('GET', `/v1/checkout/sessions/${encodeURIComponent(sessionId)}`);
        if (session.status === 'expired') {
          return sendJson(res, 410, { ok: false, error: 'This Stripe Checkout session has expired.' });
        }
        if (session.payment_status !== 'paid') {
          return sendJson(res, 202, {
            ok: true,
            paid: false,
            payment_status: session.payment_status || 'unpaid',
          });
        }

        const issued = issueLicenseFromPaidSession(session);
        return sendJson(res, 200, {
          ok: true,
          paid: true,
          license: {
            id: issued.id,
            tier: issued.tier,
            seats: issued.seats,
            email: issued.email,
            mode: issued.mode,
            issued_at: issued.issued_at,
            updates_until: issued.updates_until,
            license_key: issued.license_key,
            pubkey_sha256_prefix: signingKeys.sha256Prefix,
          },
        });
      }

      if (pathname === '/api/webhooks/stripe' && method === 'POST') {
        if (!webhookSecret) {
          return sendJson(res, 501, { error: 'Stripe webhook secret not configured on this instance' });
        }
        const rawBody = await readBodyRaw(req, 65536);
        const sigHeader = req.headers['stripe-signature'];
        if (!verifyStripeWebhookSignature(rawBody, sigHeader, webhookSecret)) {
          return sendJson(res, 400, { error: 'Invalid Stripe-Signature header' });
        }
        let event;
        try {
          event = JSON.parse(rawBody);
        } catch {
          return sendJson(res, 400, { error: 'Invalid webhook JSON' });
        }

        // Strict event livemode isolation
        const eventMode = event.livemode === true ? 'live' : 'test';
        if (stripe.mode !== 'unconfigured' && eventMode !== stripe.mode) {
          return sendJson(res, 403, { error: 'Webhook livemode does not match server Stripe mode' });
        }

        const obj = event.data?.object || {};
        if (
          (event.type === 'checkout.session.completed' || event.type === 'checkout.session.async_payment_succeeded') &&
          obj.payment_status === 'paid'
        ) {
          issueLicenseFromPaidSession(obj);
        } else if (event.type === 'checkout.session.async_payment_failed') {
          revokeLicenseByPaymentIntentOrSession(db, {
            stripeSessionId: obj.id,
            reason: 'async_payment_failed',
          });
        } else if (event.type === 'charge.refunded') {
          revokeLicenseByPaymentIntentOrSession(db, {
            paymentIntentId: typeof obj.payment_intent === 'string' ? obj.payment_intent : obj.payment_intent?.id,
            reason: 'charge_refunded',
          });
        } else if (event.type === 'charge.dispute.created') {
          revokeLicenseByPaymentIntentOrSession(db, {
            paymentIntentId: typeof obj.payment_intent === 'string' ? obj.payment_intent : obj.payment_intent?.id,
            reason: 'charge_dispute',
          });
        }

        return sendJson(res, 200, { received: true });
      }

      if (method === 'GET' || method === 'HEAD') {
        return serveStatic(req, res, pathname);
      }

      return sendJson(res, 405, { error: 'Method not allowed' });
    } catch (err) {
      const status = Number.isInteger(err?.statusCode) ? err.statusCode : 500;
      const safeMsg = status < 500 ? err.message : 'Internal server error';
      if (status >= 500) {
        console.error('[equinox-site] error:', err?.message || err);
      }
      return sendJson(res, status, { error: safeMsg });
    }
  }

  return {
    handler,
    db,
    signingKeys,
    close() {
      db.close();
    },
  };
}

// Direct CLI start
const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  loadDotEnvIfPresent(path.join(__dirname, '.env'));
  const host = process.env.HOST || '127.0.0.1';
  const port = Number(process.env.PORT || 3195);
  const app = createApp();
  const server = http.createServer(app.handler);

  server.listen(port, host, () => {
    console.log(
      `[equinox-site] listening on http://${host}:${port} (stripe=${process.env.STRIPE_SECRET_KEY ? (process.env.STRIPE_SECRET_KEY.startsWith('sk_live_') || process.env.STRIPE_SECRET_KEY.startsWith('rk_live_') ? 'live' : 'test') : 'unconfigured'}, pubkey=${app.signingKeys.sha256Prefix})`
    );
  });

  const shutdown = () => {
    server.close(() => {
      app.close();
      process.exit(0);
    });
  };
  process.on('SIGTERM', shutdown);
  process.on('SIGINT', shutdown);
}
