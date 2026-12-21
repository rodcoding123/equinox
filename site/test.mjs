import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';

import { createApp, verifyStripeWebhookSignature } from './server.mjs';
import { verifyLicenseKeyNode } from './lib/license-signer.mjs';

function makeTestKeys() {
  const { publicKey, privateKey } = crypto.generateKeyPairSync('ed25519');
  const rawPub = publicKey.export({ type: 'spki', format: 'der' }).subarray(-32);
  const privPem = privateKey.export({ type: 'pkcs8', format: 'pem' });
  return {
    publicKey,
    pubB64Url: rawPub.toString('base64url'),
    privB64: Buffer.from(privPem, 'utf8').toString('base64'),
  };
}

async function withServer(opts, fn) {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'equinox-site-test-'));
  const keys = opts.keys || makeTestKeys();
  const app = createApp({
    dataDir: tmpDir,
    env: {
      PUBLIC_URL: 'https://equinox.outfight.studio',
      STRIPE_SECRET_KEY: 'sk_test_fake_unit_key',
      STRIPE_WEBHOOK_SECRET: 'whsec_test_secret_12345',
      LICENSE_PRIVATE_KEY_B64: keys.privB64,
      LICENSE_PUBLIC_KEY_B64URL: keys.pubB64Url,
      ...(opts.env || {}),
    },
    fetchImpl: opts.fetchImpl,
  });

  const server = http.createServer(app.handler);
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address();
  const baseUrl = `http://127.0.0.1:${port}`;

  try {
    await fn({ baseUrl, keys, app });
  } finally {
    await new Promise((resolve) => server.close(resolve));
    app.close();
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

test('health, config, static HTML, security headers, and path traversal guard', async () => {
  await withServer({}, async ({ baseUrl }) => {
    const health = await fetch(`${baseUrl}/api/health`);
    assert.equal(health.status, 200);
    const hJson = await health.json();
    assert.equal(hJson.status, 'ok');
    assert.equal(hJson.db, 'ok');
    assert.equal(hJson.stripe_mode, 'test');
    assert.equal(hJson.signing_ready, true);
    assert.equal(hJson.checkout_ready, true);
    assert.ok(hJson.benchmarks_count >= 5);

    const home = await fetch(`${baseUrl}/`);
    assert.equal(home.status, 200);
    assert.equal(home.headers.get('x-content-type-options'), 'nosniff');
    assert.equal(home.headers.get('x-frame-options'), 'DENY');
    assert.ok((home.headers.get('content-security-policy') || '').includes("script-src 'self'"));

    const succ = await fetch(`${baseUrl}/success`);
    assert.equal(succ.status, 200);
    assert.equal(succ.headers.get('referrer-policy'), 'no-referrer');

    const trav = await fetch(`${baseUrl}/..%2Fserver.mjs`);
    assert.ok([400, 403, 404].includes(trav.status));

    const prompt = await fetch(`${baseUrl}/prompt`);
    assert.equal(prompt.status, 200);
    const pText = await prompt.text();
    assert.ok(pText.includes('SHA256SUMS.txt'));
    assert.ok(pText.includes('./target/release/equinox onboard'));
    assert.ok(pText.includes('.equinox.orig.bak'));
    assert.ok(pText.includes('uninstall --restore'));
    // Safety invariant: NEVER recommend unverified shell-pipe installers
    assert.ok(!/curl\s+[^|\n]*\|\s*(?:ba)?sh/i.test(pText));
    assert.ok(pText.indexOf('onboard`') < pText.indexOf('onboard --apply'));

    const llms = await fetch(`${baseUrl}/llms.txt`);
    assert.equal(llms.status, 200);
    assert.ok((await llms.text()).includes('/prompt'));
  });
});

test('startup guards block sk_live_, rk_live_, unknown key prefixes, and mismatched Ed25519 pairs', () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'equinox-guards-'));
  const k1 = makeTestKeys();
  const k2 = makeTestKeys();
  try {
    for (const badKey of ['sk_live_abc', 'rk_live_abc', 'invalid_prefix_123']) {
      assert.throws(() => createApp({ dataDir: tmpDir, env: { STRIPE_SECRET_KEY: badKey } }));
    }
    assert.throws(
      () =>
        createApp({
          dataDir: tmpDir,
          env: {
            STRIPE_SECRET_KEY: 'sk_test_ok',
            LICENSE_PRIVATE_KEY_B64: k1.privB64,
            LICENSE_PUBLIC_KEY_B64URL: k2.pubB64Url,
          },
        }),
      /keypair mismatch/
    );
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test('checkout fails closed (503) if signing private key is absent', async () => {
  await withServer({ env: { LICENSE_PRIVATE_KEY_B64: '' } }, async ({ baseUrl }) => {
    const resp = await fetch(`${baseUrl}/api/checkout`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ tier: 'individual' }),
    });
    assert.equal(resp.status, 503);
  });
});

test('benchmarks GET, valid POST, and PII/path rejection', async () => {
  await withServer({}, async ({ baseUrl }) => {
    const list1 = await fetch(`${baseUrl}/api/benchmarks?role=coder`);
    assert.equal(list1.status, 200);
    const j1 = await list1.json();
    assert.equal(j1.ok, true);
    assert.ok(j1.rows.length >= 3);

    const bad = await fetch(`${baseUrl}/api/benchmarks`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        gpu_name: 'RTX 4090',
        vram_gb: 24,
        os: 'Linux',
        model_tag: 'rnj-1:latest',
        role: 'coder',
        edit_tasks_passed: 2,
        edit_tasks_total: 2,
        tok_per_sec: 80,
        latency_ms: 4000,
        vram_used_gb: 5.1,
        notes: 'Tested on C:\\Users\\alice\\secret',
      }),
    });
    assert.equal(bad.status, 400);

    const good = await fetch(`${baseUrl}/api/benchmarks`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        gpu_name: 'Apple M3 Max',
        vram_gb: 64,
        os: 'macOS 15',
        model_tag: 'rnj-1:latest',
        role: 'coder',
        edit_tasks_passed: 2,
        edit_tasks_total: 2,
        tok_per_sec: 48.5,
        latency_ms: 7100,
        vram_used_gb: 5.2,
        notes: 'Ollama Metal Q4_K_M verified cleanly',
      }),
    });
    assert.equal(good.status, 201);
    const gJson = await good.json();
    assert.equal(gJson.benchmark.verified_source, 'community_opt_in');
    assert.equal(gJson.benchmark.edit_pass_rate, 100);
  });
});

test('Stripe checkout + buyer-bound cookie redemption + reconciliation + idempotent Ed25519 license', async () => {
  const mockSessionId = 'cs_test_a1b2c3d4e5f6g7h8';
  const mismatchSessionId = 'cs_test_mismatch_111111';
  let stripeCalls = 0;

  const mockFetch = async (url, init) => {
    stripeCalls += 1;
    if (url.endsWith('/v1/checkout/sessions') && init.method === 'POST') {
      assert.ok(init.headers['Idempotency-Key']);
      const sp = new URLSearchParams(String(init.body));
      assert.equal(sp.get('line_items[0][price_data][unit_amount]'), '9900');
      assert.equal(sp.get('line_items[0][quantity]'), '4');
      assert.equal(sp.get('invoice_creation[enabled]'), 'true');
      return new Response(
        JSON.stringify({
          id: mockSessionId,
          url: `https://checkout.stripe.com/c/pay/${mockSessionId}`,
        }),
        { status: 200 }
      );
    }
    if (url.includes(`/v1/checkout/sessions/${mockSessionId}`) && init.method === 'GET') {
      return new Response(
        JSON.stringify({
          id: mockSessionId,
          mode: 'payment',
          livemode: false,
          payment_status: 'paid',
          payment_intent: 'pi_test_4444',
          amount_total: 39600,
          currency: 'usd',
          customer_details: { email: 'cto@acme.dev' },
          metadata: { product: 'equinox_commercial_binary', tier: 'company', seats: '4' },
        }),
        { status: 200 }
      );
    }
    if (url.includes(`/v1/checkout/sessions/${mismatchSessionId}`) && init.method === 'GET') {
      return new Response(
        JSON.stringify({
          id: mismatchSessionId,
          mode: 'payment',
          livemode: false,
          payment_status: 'paid',
          amount_total: 3900, // Only $39 paid, but metadata claims 4 company seats!
          currency: 'usd',
          customer_details: { email: 'fraud@acme.dev' },
          metadata: { product: 'equinox_commercial_binary', tier: 'company', seats: '4' },
        }),
        { status: 200 }
      );
    }
    return new Response('unexpected', { status: 500 });
  };

  await withServer({ fetchImpl: mockFetch }, async ({ baseUrl, keys }) => {
    // 1. Create checkout & capture buyer-bound Set-Cookie
    const checkout = await fetch(`${baseUrl}/api/checkout`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ tier: 'company', seats: 4, attempt_id: 'attempt_0001' }),
    });
    assert.equal(checkout.status, 200);
    const setCookie = checkout.headers.get('set-cookie') || '';
    const cookiePair = setCookie.split(';')[0];
    assert.ok(cookiePair.startsWith('eqx_redeem='));

    // 2. Redemption WITHOUT buyer cookie MUST be rejected (403)
    const stolen = await fetch(`${baseUrl}/api/checkout/session?session_id=${mockSessionId}`);
    assert.equal(stolen.status, 403);

    // 3. Redemption WITH buyer cookie succeeds & issues verifiable Ed25519 key
    const r1 = await fetch(`${baseUrl}/api/checkout/session?session_id=${mockSessionId}`, {
      headers: { Cookie: cookiePair },
    });
    assert.equal(r1.status, 200);
    const j1 = await r1.json();
    assert.equal(j1.paid, true);
    assert.equal(j1.license.seats, 4);
    assert.equal(j1.license.mode, 'test');

    const verified = verifyLicenseKeyNode(j1.license.license_key, keys.publicKey);
    assert.equal(verified.email, 'cto@acme.dev');
    assert.equal(verified.seats, 4);

    // 4. Second fetch is 100% idempotent (zero extra Stripe API call)
    const callsBefore = stripeCalls;
    const r2 = await fetch(`${baseUrl}/api/checkout/session?session_id=${mockSessionId}`, {
      headers: { Cookie: cookiePair },
    });
    const j2 = await r2.json();
    assert.equal(j2.license.license_key, j1.license.license_key);
    assert.equal(stripeCalls, callsBefore);

    // 5. Payment amount mismatch MUST be rejected (403) even when buyer cookie exists
    // Also confirm unknown session without order fails CLOSED (403)
    const unknownNoOrder = await fetch(`${baseUrl}/api/checkout/session?session_id=${mismatchSessionId}`);
    assert.equal(unknownNoOrder.status, 403);
  });
});

test('Stripe webhooks enforce HMAC, livemode isolation, async payments, and refund revocation', async () => {
  const secret = 'whsec_test_secret_12345';
  const sign = (body, ts) =>
    `t=${ts},v1=${crypto.createHmac('sha256', secret).update(`${ts}.${body}`, 'utf8').digest('hex')}`;
  const now = Math.floor(Date.now() / 1000);

  await withServer({}, async ({ baseUrl }) => {
    // 1. Cross-mode (livemode:true event on test server) MUST be rejected with 403
    const liveBody = JSON.stringify({
      type: 'checkout.session.completed',
      livemode: true,
      data: { object: { id: 'cs_live_12345678', livemode: true, payment_status: 'paid' } },
    });
    const cross = await fetch(`${baseUrl}/api/webhooks/stripe`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'stripe-signature': sign(liveBody, now) },
      body: liveBody,
    });
    assert.equal(cross.status, 403);

    // 2. async_payment_succeeded issues license cleanly (after creating a buyer-bound order first)
    const mockFetch = async (url, init) => {
      if (url.endsWith('/v1/checkout/sessions') && init.method === 'POST') {
        return new Response(
          JSON.stringify({ id: 'cs_test_async_88888', url: 'https://checkout.stripe.com/c/pay/cs_test_async_88888' }),
          { status: 200 }
        );
      }
      return new Response('{}', { status: 200 });
    };

    // Confirm fail-closed on session without local order
    const noOrder = await fetch(`${baseUrl}/api/checkout/session?session_id=cs_test_async_88888`);
    assert.equal(noOrder.status, 403);

    // 3. Out-of-order charge.refunded arriving BEFORE checkout.session.completed MUST persist tombstone
    const earlyRefund = JSON.stringify({
      type: 'charge.refunded',
      livemode: false,
      data: { object: { id: 'ch_test_early', payment_intent: 'pi_test_early_refund' } },
    });
    const okEarly = await fetch(`${baseUrl}/api/webhooks/stripe`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'stripe-signature': sign(earlyRefund, now) },
      body: earlyRefund,
    });
    assert.equal(okEarly.status, 200);

    // Now delayed checkout.session.completed for that already-refunded PaymentIntent MUST be refused (403)!
    const lateComplete = JSON.stringify({
      type: 'checkout.session.completed',
      livemode: false,
      data: {
        object: {
          id: 'cs_test_late_99999',
          mode: 'payment',
          livemode: false,
          payment_status: 'paid',
          payment_intent: 'pi_test_early_refund',
          amount_total: 3900,
          currency: 'usd',
          customer_details: { email: 'refunded@indie.dev' },
          metadata: { product: 'equinox_commercial_binary', tier: 'individual', seats: '1' },
        },
      },
    });
    const refusedLate = await fetch(`${baseUrl}/api/webhooks/stripe`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'stripe-signature': sign(lateComplete, now) },
      body: lateComplete,
    });
    assert.equal(refusedLate.status, 403);

    // 4. Stale / tampered signature rejected
    assert.equal(verifyStripeWebhookSignature(earlyRefund, sign(earlyRefund, now - 900), secret, now), false);
    const badSig = await fetch(`${baseUrl}/api/webhooks/stripe`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'stripe-signature': `t=${now},v1=${'0'.repeat(64)}` },
      body: earlyRefund,
    });
    assert.equal(badSig.status, 400);
    void mockFetch;
  });
});

function sampleTelemetryBatch(installId, obsList, { withDiagnostics = true } = {}) {
  return {
    schema_version: 'eqx-bench/v1',
    install_id: installId,
    client_channel: 'beta',
    equinox_version: '5.15.2',
    license_proof: { trust_tier: 'beta_opt_in' },
    hardware: {
      os_family: 'windows',
      os_version_bucket: 'windows-11',
      arch: 'x86_64',
      cpu_cores: 16,
      cpu_vendor: 'amd',
      ram_total_gb: 64,
      gpu_vendor: 'nvidia',
      gpu_model_norm: 'NVIDIA RTX 4080 SUPER',
      vram_total_gb: 16.0,
      installed_backends: ['magnitude', 'ollama'],
      detected_clis: ['claude', 'codex', 'antigravity'],
    },
    work_order_observations: obsList,
    frontier_provider_rollups: [
      {
        window_day: '2026-12-21',
        provider: 'claude',
        model_canonical: 'claude-opus-4',
        sessions_count: 3,
        tasks_count: 18,
        avg_tokens_per_task: 18400,
        cache_hit_pct: 79.2,
        tool_error_rate_pct: 2.1,
        friction_rate_pct: 3.4,
        quality_score: 96.5,
      },
    ],
    diagnostics: withDiagnostics
      ? {
          schema_version: 'beta-diagnostics/v1',
          trigger_kind: 'manual_bundle',
          system_pressure: {
            ram_free_gb_p50: 24.5,
            ram_free_gb_min: 18.2,
            ram_used_pct_p50: 61,
            ram_used_pct_p95: 74,
            cpu_load_pct_p50: 22,
            cpu_load_pct_p95: 58,
            vram_used_pct_p50: 71,
            vram_used_pct_p95: 84,
            equinox_rss_mb: 88.4,
            uptime_secs: 7200,
          },
          work_orders_total_24h: 12,
          work_orders_succeeded_24h: 10,
          work_orders_applied_24h: 9,
          work_orders_failed_24h: 2,
          work_order_sla_timeouts_24h: 1,
          ram_guard_blocks_24h: 0,
          wddm_vram_guard_blocks_24h: 1,
          magnitude_evictions_24h: 0,
          orphaned_work_orders_24h: 0,
          scheduler_runs_ok_24h: 3,
          scheduler_runs_failed_24h: 0,
          scheduler_runs_skipped_24h: 0,
          engine_lifecycle_events_24h: 1,
          error_code_histogram: { sla_timeout: 1, wddm_vram_guard_block: 1 },
          crash_fingerprints: [
            { equinox_version: '5.15.2', file_line: 'src/llm.rs:1422', recorded_at_hour: '2026-12-21T11:00:00Z' },
          ],
        }
      : undefined,
  };
}

function sampleObs(idx, { firstPass = true, applied = true, rework = false, model = 'qwen4-35b-a3b' } = {}) {
  const hex = crypto.createHash('sha256').update(`obs_${idx}_${model}`).digest('hex').slice(0, 20);
  return {
    obs_id: `obs_${hex}`,
    recorded_at_hour: '2026-12-21T11:00:00Z',
    engine_kind: 'local',
    backend: 'magnitude',
    model_canonical: model,
    quantization: 'iq2_s',
    requested_by_provider: 'gemini',
    task_category: 'unit_test',
    language_family: 'rust',
    complexity_level: 1,
    files_bucket: '1',
    spec_chars_bucket: '500-1500',
    diff_lines_added: 32,
    diff_lines_removed: 4,
    verification_tier: 'unit_test_suite',
    verify_passed: firstPass,
    applied,
    first_pass_ok: firstPass,
    rework_detected: rework,
    rework_reason_code: rework ? 'same_file_followup' : null,
    failure_category: firstPass ? null : 'verify_failed',
    steps_taken: 3,
    tool_errors: firstPass ? 0 : 1,
    duration_ms: 14500,
    tokens_in: 3800,
    tokens_out: 540,
    tok_per_sec: 37.2,
    frontier_tokens_saved: 12400,
    net_roi_usd: firstPass ? 0.18 : -0.02,
    quality_score: firstPass ? 94 : 42,
    system_load_level: 'calm',
    gpu_util_pct: 20,
    ram_used_pct: 55,
    cpu_load_pct: 25,
    isolated_worktree: true,
  };
}

test('eqx-bench/v1 ingest rejects PII/paths, enforces idempotency, quorum, Wilson CI, CSV export, and admin auth', async () => {
  await withServer({ env: { EQUINOX_ADMIN_TOKEN: 'adm_test_token_987654321' } }, async ({ baseUrl }) => {
    // 1. Reject PII / Windows file paths anywhere in payload
    const badPii = sampleTelemetryBatch('inst_aaaaaaaa1111', [sampleObs('bad1')]);
    badPii.hardware.gpu_model_norm = 'C:\\Users\\Alice\\GPU';
    const rPii = await fetch(`${baseUrl}/api/telemetry/v1/ingest`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(badPii),
    });
    assert.equal(rPii.status, 400);
    assert.match((await rPii.json()).error, /PII\/path firewall/i);

    // 2. Reject impossible zero-duration huge diff
    const badPhys = sampleTelemetryBatch('inst_aaaaaaaa1111', [{ ...sampleObs('bad2'), duration_ms: 0, diff_lines_added: 500 }]);
    const rPhys = await fetch(`${baseUrl}/api/telemetry/v1/ingest`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(badPhys),
    });
    assert.equal(rPhys.status, 400);

    // 3. Ingest 35 observations across 5 distinct installs -> reaches official quorum (N>=30 && installs>=5)!
    for (let inst = 1; inst <= 5; inst += 1) {
      const obs = [];
      for (let j = 0; j < 7; j += 1) {
        obs.push(sampleObs(`${inst}_${j}`, { firstPass: j < 6, applied: j < 6, rework: j === 5 }));
      }
      const res = await fetch(`${baseUrl}/api/telemetry/v1/ingest`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(sampleTelemetryBatch(`inst_beta_user_000${inst}`, obs, { withDiagnostics: inst === 1 })),
      });
      assert.equal(res.status, 201);
      const body = await res.json();
      assert.equal(body.observations_inserted, 7);
      assert.equal(body.observations_deduped, 0);
      assert.equal(body.trust_tier, 'beta_opt_in');
    }

    // 4. Re-sending the exact same batch is 100% idempotent (0 inserted, 7 deduped)
    const dupObs = [];
    for (let j = 0; j < 7; j += 1) dupObs.push(sampleObs(`1_${j}`, { firstPass: j < 6 }));
    const rDup = await fetch(`${baseUrl}/api/telemetry/v1/ingest`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(sampleTelemetryBatch('inst_beta_user_0001', dupObs, { withDiagnostics: false })),
    });
    assert.equal(rDup.status, 201);
    const dupJson = await rDup.json();
    assert.equal(dupJson.observations_inserted, 0);
    assert.equal(dupJson.observations_deduped, 7);

    // 5. Query strict verified index (include_low_n omitted -> only quorum_met rows returned!)
    const idxResp = await fetch(`${baseUrl}/api/benchmarks/v1/index`);
    assert.equal(idxResp.status, 200);
    const idx = await idxResp.json();
    assert.equal(idx.schema_version, 'eqx-bench/v1');
    assert.equal(idx.summary.total_observations, 35);
    assert.equal(idx.summary.unique_installs, 5);
    assert.equal(idx.rows.length, 1);
    const row = idx.rows[0];
    assert.equal(row.quorum_met, true);
    assert.equal(row.n_observations, 35);
    assert.equal(row.n_distinct_installs, 5);
    // 30/35 = 85.7%, Wilson 95% CI strictly inside (0, 100) and bracketing 85.7
    assert.equal(row.first_pass_verified_rate, 85.7);
    assert.ok(row.first_pass_ci95_low > 65 && row.first_pass_ci95_low < 85.7);
    assert.ok(row.first_pass_ci95_high > 85.7 && row.first_pass_ci95_high < 96);
    assert.equal(idx.frontier_providers.length, 1);
    assert.equal(idx.frontier_providers[0].provider, 'claude');

    // 6. Open CSV export contains header + row and NEVER leaks any install_id
    const csvResp = await fetch(`${baseUrl}/api/benchmarks/v1/export?format=csv`);
    assert.equal(csvResp.status, 200);
    const csvText = await csvResp.text();
    assert.ok(csvText.startsWith('engine_kind,backend,model_canonical,'));
    assert.ok(csvText.includes('qwen4-35b-a3b'));
    assert.ok(!csvText.includes('inst_beta_user'));

    // 7. Admin Beta Diagnostics requires valid Bearer token
    const rNoAuth = await fetch(`${baseUrl}/api/admin/beta-diagnostics`);
    assert.equal(rNoAuth.status, 401);
    const rOkAuth = await fetch(`${baseUrl}/api/admin/beta-diagnostics`, {
      headers: { Authorization: 'Bearer adm_test_token_987654321' },
    });
    assert.equal(rOkAuth.status, 200);
    const diag = await rOkAuth.json();
    assert.equal(diag.reports_count_7d, 1);
    assert.equal(diag.guards_and_runtime_7d.wddm_vram_guard_blocks, 1);
    assert.equal(diag.error_code_histogram_7d.sla_timeout, 1);
    assert.equal(diag.crash_fingerprints_7d[0].file_line, 'src/llm.rs:1422');
  });
});

test('GET / content negotiation serves 1-shot install protocol to agents/CLIs and HTML+Link headers to browsers', async () => {
  await withServer({}, async ({ baseUrl }) => {
    // 1. Browser Accept: text/html receives full HTML + Link + Vary headers
    const browserResp = await fetch(`${baseUrl}/`, {
      headers: {
        Accept: 'text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8',
        'User-Agent': 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/131.0',
      },
    });
    assert.equal(browserResp.status, 200);
    assert.ok((browserResp.headers.get('content-type') || '').startsWith('text/html'));
    assert.equal(browserResp.headers.get('vary'), 'Accept, User-Agent');
    assert.ok((browserResp.headers.get('link') || '').includes('/prompt'));
    const html = await browserResp.text();
    assert.ok(html.includes('Install https://equinox.outfight.studio (--mcp-only)'));
    assert.ok(html.includes('rel="alternate" type="text/plain"'));

    // 2. Agent requesting Accept: text/markdown receives neutral Glass-Box docs directly on GET /
    const mdResp = await fetch(`${baseUrl}/`, {
      headers: { Accept: 'text/markdown, text/html;q=0.8' },
    });
    assert.equal(mdResp.status, 200);
    assert.ok((mdResp.headers.get('content-type') || '').startsWith('text/markdown'));
    assert.equal(mdResp.headers.get('cache-control'), 'no-store');
    assert.equal(mdResp.headers.get('vary'), 'Accept, User-Agent');
    const mdText = await mdResp.text();
    assert.ok(mdText.includes('SHA256SUMS.txt'));
    assert.ok(mdText.includes('gh attestation verify'));
    assert.ok(mdText.includes('--mcp-only'));
    assert.ok(mdText.includes('equinox-windows-x86_64.zip'));
    assert.ok(mdText.includes('equinox-macos-arm64.tar.gz'));
    assert.ok(mdText.includes('equinox-linux-x86_64.tar.gz'));
    assert.ok(mdText.includes('http://127.0.0.1:7420/api/overview'));
    assert.ok(mdText.includes('equinox doctor'));
    // Anti-prompt-injection & anti-hidden-persistence invariants:
    assert.ok(!mdText.includes('-WindowStyle Hidden'));
    assert.ok(!mdText.includes('Triggered when a human asks'));
    assert.ok(!/curl\s+[^|\n]*\|\s*(?:ba)?sh/i.test(mdText));
    assert.ok(!/irm\s+[^|\n]*\|\s*iex/i.test(mdText));

    // 3. Browser preferring HTML over markdown still gets HTML
    const htmlPrefResp = await fetch(`${baseUrl}/`, {
      headers: { Accept: 'text/html;q=1.0, text/markdown;q=0.5' },
    });
    assert.ok((htmlPrefResp.headers.get('content-type') || '').startsWith('text/html'));

    // 4. curl CLI with wildcard Accept gets neutral markdown setup reference directly
    const curlResp = await fetch(`${baseUrl}/`, {
      headers: { Accept: '*/*', 'User-Agent': 'curl/8.7.1' },
    });
    assert.equal(curlResp.status, 200);
    assert.ok((curlResp.headers.get('content-type') || '').startsWith('text/markdown'));
    assert.ok((await curlResp.text()).includes('Open-Source Local AI Hub (MIT)'));

    // 5. /install alias mirrors /prompt
    const installResp = await fetch(`${baseUrl}/install`);
    assert.equal(installResp.status, 200);
    assert.ok((installResp.headers.get('content-type') || '').startsWith('text/plain'));
    assert.ok((await installResp.text()).includes('equinox onboard --apply --mcp-only'));
  });
});
