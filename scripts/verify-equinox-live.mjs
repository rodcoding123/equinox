// verify-equinox-live.mjs
// Node.js ESM smoke verifier for Equinox live services

const BASE = process.env.EQUINOX_URL || 'http://127.0.0.1:7420';

async function check(path, validate) {
  const start = performance.now();
  const res = await fetch(`${BASE}${path}`);
  const ms = (performance.now() - start).toFixed(1);
  if (!res.ok) throw new Error(`HTTP ${res.status} for ${path}`);
  const data = await res.json();
  const detail = validate(data);
  if (!detail) throw new Error(`Validation failed for ${path}`);
  console.log(`[OK] ${path} (${ms}ms) — ${detail}`);
}

async function main() {
  await check('/api/orchestrator/master', (d) =>
    typeof d.auto_wake_enabled === 'boolean' && d.channels
      ? `auto_wake=${d.auto_wake_enabled}, relay_online=${d.channels.antigravity_relay_online}, urgent=${d.urgent_unread_peer_messages}`
      : false
  );
  await check('/api/orchestrator/topology', (d) =>
    d.local_gpu && d.hub
      ? `gpu=${d.local_gpu.model}, busy=${d.local_gpu.busy}, queue=${d.local_gpu.queued_count}`
      : false
  );
  await check('/api/orchestrator/dispatch-queue?provider=gemini', (d) =>
    Array.isArray(d.items) ? `queued=${d.items.length}` : false
  );
  await check('/api/active-economy', (d) =>
    typeof d.enabled === 'boolean' && typeof d.shadow_copilot_enabled === 'boolean'
      ? `enabled=${d.enabled}, shadow=${d.shadow_copilot_enabled}, runs=${d.total_shadow_runs ?? 0}`
      : false
  );
}

main().catch((err) => {
  console.error(`[FAIL] ${err.message}`);
  process.exit(1);
});
