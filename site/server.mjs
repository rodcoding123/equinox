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
  insertBenchmark,
  listBenchmarks,
  openSiteDb,
  revokeLicenseByPaymentIntentOrSession,
  saveCheckoutOrder,
  saveLicenseIdempotent,
} from './lib/db.mjs';
import { loadSigningKeys, signLicensePayload } from './lib/license-signer.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const PUBLIC_DIR = path.join(__dirname, 'public');
const SITE_VERSION = '5.15.0';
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
    res.writeHead(200, {
      'Content-Type': mime,
      'Cache-Control': isHtml ? 'no-store' : 'public, max-age=300',
    });
    if (req.method === 'HEAD') {
      res.end();
      return;
    }
    fs.createReadStream(fullPath).pipe(res);
  }

  async function handler(req, res) {
    try {
      const url = new URL(req.url || '/', 'http://localhost');
      const pathname = url.pathname;
      const method = req.method || 'GET';

      if (pathname === '/prompt' && (method === 'GET' || method === 'HEAD')) {
        const text = [
          '# Equinox Zero-Friction Safe Onboarding Protocol (v5.15.0)',
          '# Give this URL to Claude Code, OpenAI Codex, or Gemini / Antigravity.',
          '# Security rules: NEVER execute unverified shell pipes. Preview every config change and keep backups.',
          '',
          'Step 1 — Check if Equinox is already installed:',
          '  Run `equinox --version`. If present, skip to Step 3.',
          '',
          'Step 2 — Install safely (verified binary or MIT source):',
          '  Option A (Official binary): Download the matching release archive + SHA256SUMS.txt from',
          '    https://github.com/outfight-studio/equinox/releases/latest',
          '    Verify the SHA-256 checksum matches BEFORE extracting `equinox`.',
          '  Option B (MIT source):',
          '    git clone https://github.com/outfight-studio/equinox.git && cd equinox',
          '    npm --prefix web ci && npm --prefix web run build && cargo build --release --locked',
          '    (Use `./target/release/equinox` or `.\\target\\release\\equinox.exe` below if not yet on PATH.)',
          '',
          'Step 3 — Preview detected AI clients & exact config edits (100% READ-ONLY DRY RUN first):',
          '  Run `./target/release/equinox onboard` (or `equinox onboard` if on PATH) — creates zero files; previews MCP, PreToolUse/PreInvocation hooks, fenced protocol rules, and Dual-Lane local GPU auto-wiring.',
          '  Show the human the planned edits and ask once for confirmation before applying.',
          '',
          'Step 4 — Connect MCP, hooks, protocol rules & local GPU safely with write-once backups:',
          '  Run `./target/release/equinox onboard --apply` (creates verified immutable *.equinox.orig.bak once; wires MCP, PreToolUse + Antigravity PreInvocation hooks, RTK filter, CLAUDE.md/AGENTS.md/GEMINI.md protocol blocks, and Ollama `:11434` + bundled Magnitude `:10100` Dual-Lane when factory default).',
          '',
          'Step 5 — Launch Studio & verify live handshake:',
          '  Run `./target/release/equinox serve --open` (binds localhost 127.0.0.1:7420 only, strict Origin validation, zero cloud login).',
          '  Confirm `./target/release/equinox doctor` succeeds.',
          '',
          'Rollback at any time (1 command):',
          '  Run `./target/release/equinox uninstall --restore` to surgically remove ONLY Equinox MCP entries, hooks, and fenced protocol blocks (or restore pre-existing Equinox entries) while preserving post-install user edits.',
          '',
        ].join('\n');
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
          '- Live GPU × Model Benchmark Leaderboard API: https://equinox.outfight.studio/api/benchmarks',
          '- Source Repository (MIT): https://github.com/outfight-studio/equinox',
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
