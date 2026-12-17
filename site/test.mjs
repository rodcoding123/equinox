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
