// verify-equinox-live.mjs
// Node.js ESM smoke verifier for Equinox live services

import { fetch } from 'node:node'; // global fetch is available in Node.js ESM

const BASE = process.env.EQUINOX_URL || 'http://127.0.0.1:7420';

function check(path, validate) {
  const start = performance.now();
  fetch(`${BASE}${path}`).then(res => {
    if (!res.ok) throw new Error(`HTTP ${res.status} for ${path}`);
    return res.json();
  }).then(data => {
    process.stdout.write(`[OK] ${path} (${(performance.now() - start).toFixed(2)}ms) `);
    if (!validate(data)) throw new Error(`Validation failed for ${path}`);
    console.log('PASS');
  }).catch(err => {
    console.error(`FAIL ${path}: ${err.message}`);
    process.exit(1);
  });
}

async function main() {
  // 1. /api/orchestrator/master
  const master = await fetch(`${BASE}/api/orchestrator/master`).then(r => r.json());
  check('/api/orchestrator/master', d =>
    typeof d.auto_wake_enabled === 'boolean' && d.channels && Array.isArray(d.channels)
  );

  // 2. /api/orchestrator/topology
  const topology = await fetch(`${BASE}/api/orchestrator/topology`).then(r => r.json());
  check('/api/orchestrator/topology', d =>
    typeof d.local_gpu === 'boolean' && typeof d.hub === 'boolean' && d.local_gpu && d.hub
  );

  // 3. /api/orchestrator/dispatch-queue?provider=gemini
  const queue = await fetch(`${BASE}/api/orchestrator/dispatch-queue?provider=gemini`).then(r => r.json());
  check('/api/orchestrator/dispatch-queue?provider=gemini', d =>
    Array.isArray(d.items) && d.items.length > 0
  );
}

main().catch(() => process.exit(1));
