/**
 * Committed zero-side-effect frontend invariant test suite for Equinox Magnitude P0-P4
 * (Cycles 6-9: F-H02, F-M02, F-M03, F-M09, F-L01, F-L03, M-07, M-08, L-04, N-L01).
 *
 * Run with: node web/test_magnitude_selectors.mjs
 */
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const require = createRequire(import.meta.url);
const ts = require(path.join(__dirname, 'node_modules', 'typescript'));

function loadTsModule(relPath, mocks = {}) {
  const fullPath = path.join(__dirname, relPath);
  const src = fs.readFileSync(fullPath, 'utf8');
  const transpiled = ts.transpileModule(src, {
    compilerOptions: {
      module: ts.ModuleKind.CommonJS,
      target: ts.ScriptTarget.ES2022,
      esModuleInterop: true,
    },
    fileName: fullPath,
  }).outputText;

  const mod = { exports: {} };
  const customRequire = (spec) => {
    if (Object.prototype.hasOwnProperty.call(mocks, spec)) {
      return mocks[spec];
    }
    throw new Error(`Unexpected import '${spec}' in ${relPath}`);
  };
  const fn = new Function('exports', 'require', 'module', '__filename', '__dirname', transpiled);
  fn(mod.exports, customRequire, mod, fullPath, path.dirname(fullPath));
  return mod.exports;
}

const selectors = loadTsModule('src/selectors.ts', {
  './i18n': {
    getLocale: () => 'en',
    t: (_pt, en) => en,
  },
});

const {
  endpointsEqualCaseSensitivePath,
  isLoopbackEndpointUrl,
  classifyEndpointToBackend,
  shouldResetRemoteConsent,
  mergeInstallJobState,
  reconcileSetupSnapshot,
  reconcileSseInstallJob,
  createSetupSyncState,
  applySetupSnapshot,
  applySetupSseEvent,
  resolveArenaModelEndpoint,
  formatInstallJobFeedback,
  createHfSearchState,
  startManualHfSearch,
  startAutoHfRefresh,
  settleManualHfSearch,
  settleAutoHfRefresh,
  clearHfSearchState,
} = selectors;

// 1. F-L03: Exact Rust-parity loopback & endpoint backend classification (including empty `?`/`#` & whitespace!)
for (const [url, expected] of [
  ['https://127.example.test/v1', false],
  ['http://127.example.test:11434/v1', false],
  ['http://127.0.0.1:11434/v1', true],
  ['http://127.0.0.2:18080/Team/v1', true],
  ['http://127.255.255.254:18080/v1', true],
  ['http://127.999.0.1:11434/v1', false],
  ['http://localhost:10100/inference/v1', true],
  ['http://[::1]:11434/v1', true],
  ['http://user:pass@127.0.0.1:11434/v1', false],
  ['http://127.0.0.1:11434/v1?x=1', false],
  ['http://127.0.0.1:11434/v1#frag', false],
  ['http://127.0.0.1:11434/v1?', false],
  ['http://127.0.0.1:11434/v1#', false],
  ['http://localhost:11434/has space', false],
  ['ftp://127.0.0.1:11434/v1', false],
  ['https://gateway.example/Team/v1', false],
  ['', false],
]) {
  assert.equal(
    isLoopbackEndpointUrl(url),
    expected,
    `F-L03: isLoopbackEndpointUrl(${JSON.stringify(url)}) expected ${expected}`
  );
}

for (const [url, expected] of [
  ['http://127.0.0.1:18080/Team/inference/v1', 'custom'],
  ['http://127.0.0.1:18080/inference/v1', 'magnitude'],
  ['http://127.0.0.1:18080/inference/v1/', 'magnitude'],
  ['http://127.0.0.1:10100/inference/v1', 'magnitude'],
  ['http://127.0.0.1:10100/Team/v1', 'magnitude'],
  ['http://127.0.0.1:11434/inference/v1', 'ollama'],
  ['http://127.0.0.1:11434/v1', 'ollama'],
  ['http://127.0.0.1:11434/v1?', 'custom'],
  ['http://127.0.0.1:11434/v1#', 'custom'],
  ['http://localhost:11434/has space', 'custom'],
  ['http://127.0.0.1:8080/v1', 'llama-server'],
  ['http://127.0.0.1:1234/v1', 'lm-studio'],
  ['https://gateway.example/Team/v1', 'custom'],
  ['', null],
]) {
  assert.equal(
    classifyEndpointToBackend(url),
    expected,
    `F-L03: classifyEndpointToBackend(${JSON.stringify(url)}) expected ${expected}`
  );
}

// 2. M-07 + F-M09: Case-sensitive endpoint identity & remote consent reset
assert.equal(
  endpointsEqualCaseSensitivePath('http://127.0.0.1:18080/Team/v1', 'http://127.0.0.1:18080/team/v1'),
  false
);
assert.equal(
  endpointsEqualCaseSensitivePath('http://127.0.0.1:18080/Team/v1/', 'http://127.0.0.1:18080/Team/v1'),
  true
);
assert.equal(
  shouldResetRemoteConsent('https://gateway.example/Team/v1', 'https://gateway.example/team/v1'),
  true,
  'F-M09: Changing /Team/v1 -> /team/v1 MUST reset remote HTTPS consent!'
);
assert.equal(
  shouldResetRemoteConsent('https://gateway.example/Team/v1', 'https://gateway.example/Team/v1/'),
  false
);
assert.equal(
  shouldResetRemoteConsent('https://gateway.example/Team/v1', 'https://gateway.example/Team/v2'),
  true
);

// 3. M-08 + M3 + F-M02: Executable cross-daemon SetupSyncState ordering & duplicate terminal dedup
const jobAIdle = { state: 'idle', percent: 0, step: '', message: '', instance_id: 'A', revision: 0 };
const jobADone = { state: 'done', percent: 100, step: 'ok', message: 'A', instance_id: 'A', revision: 5 };
const jobBIdle = { state: 'idle', percent: 0, step: '', message: '', instance_id: 'B', revision: 0 };
const jobBRun = { state: 'running', percent: 40, step: 'dl', message: 'B', instance_id: 'B', revision: 1 };
const jobBRunLowerPct = { state: 'running', percent: 10, step: 'dl', message: 'B', instance_id: 'B', revision: 1 };
const jobBDone = { state: 'done', percent: 100, step: 'ok', message: 'B', instance_id: 'B', revision: 2, outcome_code: 'ollama_activated', model_name: 'b-model' };

assert.deepEqual(mergeInstallJobState(jobBRun, jobBIdle), jobBRun);
assert.deepEqual(mergeInstallJobState(jobBRun, jobBRunLowerPct), jobBRun);
assert.deepEqual(mergeInstallJobState(jobBRun, jobBDone), jobBDone);
assert.deepEqual(mergeInstallJobState(jobBDone, jobBRun), jobBDone);
assert.deepEqual(
  mergeInstallJobState(jobBIdle, jobADone, { retiredInstanceIds: new Set(['A']) }),
  jobBIdle
);
assert.deepEqual(mergeInstallJobState(jobBRun, jobADone, { staleSnapshot: true }), jobBRun);
assert.deepEqual(mergeInstallJobState(jobADone, jobBIdle, { staleSnapshot: false }), jobBIdle);

// Executable F-M02 Cycle 9 Counterexample 1: Daemon A settings loaded -> Daemon B running SSE arrives
// -> MUST NOT create mixed `{ coder_model: 'A-model', install_job: { instance_id: 'B' } }`!
// -> Late stale snapshot from A is rejected -> Coherent snapshot from B adopts B atomically!
{
  let sync = createSetupSyncState();
  const s1 = applySetupSnapshot(sync, { coder_model: 'A-model', install_job: jobAIdle }, false);
  assert.equal(s1.accepted, true);
  sync = s1.nextState;
  assert.equal(sync.setup.coder_model, 'A-model');
  assert.equal(sync.setup.install_job.instance_id, 'A');

  // Daemon restarts as B and emits running SSE:
  const e1 = applySetupSseEvent(sync, jobBRun);
  assert.equal(e1.accepted, true);
  assert.equal(e1.shouldRefetch, true);
  sync = e1.nextState;
  assert.equal(
    sync.setup.install_job.instance_id,
    'A',
    'F-M02: Cross-instance SSE MUST NOT mix daemon B install_job into daemon A SetupStatus!'
  );
  assert.equal(sync.pendingSseJob.instance_id, 'B');
  assert.ok(sync.retiredInstanceIds.has('A'));

  // Late HTTP snapshot from retired daemon A arrives -> MUST be rejected!
  const staleA = applySetupSnapshot(sync, { coder_model: 'A-stale', install_job: jobADone }, true);
  assert.equal(staleA.accepted, false);
  assert.equal(staleA.shouldRefetch, true);

  // Fresh coherent HTTP snapshot from daemon B arrives (even with earlier rev 0 idle!) ->
  // atomically adopts daemon B's settings + preserves buffered rev 1 running job!
  const freshB = applySetupSnapshot(sync, { coder_model: 'B-model', install_job: jobBIdle }, false);
  assert.equal(freshB.accepted, true);
  sync = freshB.nextState;
  assert.equal(sync.setup.coder_model, 'B-model');
  assert.equal(sync.setup.install_job.instance_id, 'B');
  assert.equal(sync.setup.install_job.revision, 1);
  assert.equal(sync.pendingSseJob, null);

  // Executable F-M02 Cycle 9 Counterexample 2: Replaying same terminal SSE revision twice MUST emit ONCE!
  const t1 = applySetupSseEvent(sync, jobBDone);
  assert.equal(t1.accepted, true);
  assert.equal(t1.emitTerminalEffects, true);
  sync = t1.nextState;

  const t2 = applySetupSseEvent(sync, { ...jobBDone });
  assert.equal(t2.accepted, false, 'F-M02: Duplicate terminal SSE revision MUST be deduplicated!');
  assert.equal(t2.emitTerminalEffects, false);
}

// Legacy reconcileSetupSnapshot / reconcileSseInstallJob direct assertions:
{
  const prevB = { coder_model: 'B-model', install_job: jobBRun };
  const incomingA = { coder_model: 'A-model', install_job: jobADone };
  const rec = reconcileSetupSnapshot(prevB, incomingA, {
    staleSnapshot: true,
    retiredInstanceIds: new Set(['A']),
  });
  assert.equal(rec.accepted, false);
  assert.equal(rec.shouldRefetch, true);
  assert.equal(rec.next.coder_model, 'B-model');
  const r1 = reconcileSseInstallJob(jobBRun, jobADone, new Set(['A']));
  assert.equal(r1.accepted, false);
}

// 4. F-H02 + F-M03 + L-04 + N-L01: Arena endpoint resolution & superseded toast suppression
assert.equal(
  resolveArenaModelEndpoint('http://127.0.0.1:18080/Team', 'http://127.0.0.1:11434', 'http://127.0.0.1:11434/v1'),
  'http://127.0.0.1:18080/Team/v1',
  'F-H02: Arena winner activation MUST prefer exact model endpoint_base!'
);
assert.equal(
  resolveArenaModelEndpoint(null, 'http://127.0.0.1:18080/Team/', 'http://127.0.0.1:11434/v1'),
  'http://127.0.0.1:18080/Team/v1'
);
assert.equal(
  resolveArenaModelEndpoint(null, null, 'http://127.0.0.1:18080/Team/v1'),
  'http://127.0.0.1:18080/Team/v1'
);

assert.equal(
  formatInstallJobFeedback(
    { state: 'done', percent: 100, step: '', message: 'stale', outcome_code: 'activation_superseded', model_name: 'team:model' },
    'pt',
    'team:model',
    'ollama'
  ),
  ''
);
assert.equal(
  formatInstallJobFeedback(
    { state: 'done', percent: 100, step: '', message: 'stale', outcome_code: 'activation_superseded', model_name: 'team:model' },
    'en',
    'team:model',
    'ollama'
  ),
  ''
);
const q4CfgEn = formatInstallJobFeedback(
  { state: 'done', percent: 100, step: '', message: '', outcome_code: 'qwen4_configured', model_name: 'Qwen4' },
  'en'
);
assert.ok(!/vram/i.test(q4CfgEn));
const magMissEn = formatInstallJobFeedback(
  { state: 'done', percent: 100, step: '', message: '', outcome_code: 'magnitude_model_missing', model_name: 'qwen3' },
  'en'
);
assert.ok(magMissEn.includes('magnitude pull'));

// 5. F-H02: Execute real `api.setupUninstallModel` & `api.setupInstallModel` endpoint serialization
{
  const recorded = [];
  const prevFetch = globalThis.fetch;
  const prevWindow = globalThis.window;
  const prevLocalStorage = globalThis.localStorage;
  globalThis.window = { dispatchEvent: () => {} };
  globalThis.localStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
  globalThis.fetch = async (url, init) => {
    recorded.push({ url, method: init?.method, body: JSON.parse(init?.body || '{}') });
    const payload = { ok: true, removed: 'shared-coder:7b', freed_gb: 4.2, active_model: '', message: 'ok', state: 'done', percent: 100, step: '', outcome_code: 'activation_superseded' };
    return {
      ok: true,
      status: 200,
      text: async () => JSON.stringify(payload),
      json: async () => payload,
    };
  };
  try {
    const { api } = loadTsModule('src/api.ts', {
      './i18n': {
        getLocale: () => 'en',
        t: (_pt, en) => en,
      },
    });
    await api.setupUninstallModel('shared-coder:7b', 'ollama', 'http://127.0.0.1:18080/Team/v1');
    await api.setupUninstallModel('shared-coder:7b', 'ollama');
    const arenaRes = await api.setupInstallModel('team:model', {
      backend: 'ollama',
      endpoint: resolveArenaModelEndpoint('http://127.0.0.1:18080/Team', null, null),
    });
    assert.equal(formatInstallJobFeedback(arenaRes, 'en', 'team:model', 'ollama'), '');
  } finally {
    globalThis.fetch = prevFetch;
    globalThis.window = prevWindow;
    globalThis.localStorage = prevLocalStorage;
  }
  assert.equal(recorded.length, 3);
  assert.deepEqual(recorded[0].body, {
    model_id: 'shared-coder:7b',
    backend: 'ollama',
    endpoint: 'http://127.0.0.1:18080/Team/v1',
  });
  assert.deepEqual(recorded[1].body, {
    model_id: 'shared-coder:7b',
    backend: 'ollama',
  });
  assert.deepEqual(recorded[2].body, {
    model_id: 'team:model',
    backend: 'ollama',
    endpoint: 'http://127.0.0.1:18080/Team/v1',
  });
}

// 6. Executable F-L01 + N-L01 HF search & auto-refresh interleaving regressions!
// Counterexample A (N-L01): Manual search starts while old results exist -> automatic `equinox:setup-done`
// refresh fires mid-search -> both settle -> `searching` MUST return to `false` AND latest `['new']` wins!
{
  let hf = createHfSearchState();
  const init = startManualHfSearch(hf, 'qwen');
  hf = settleManualHfSearch(init.next, init.query, init.resultSeq, init.manualSeq, ['old']);
  assert.deepEqual(hf.results, ['old']);
  assert.equal(hf.searching, false);

  // Start second manual search while previous results exist:
  const manual = startManualHfSearch(hf, 'qwen');
  hf = manual.next;
  assert.equal(hf.searching, true);

  // Concurrent `equinox:setup-done` triggers automatic refresh mid-search:
  const auto = startAutoHfRefresh(hf);
  assert.ok(auto !== null);
  hf = auto.next;

  // Automatic refresh resolves with ['new']:
  hf = settleAutoHfRefresh(hf, auto.query, auto.resultSeq, ['new']);
  assert.deepEqual(hf.results, ['new']);

  // Superseded manual search resolves late -> MUST release `searching` to `false` WITHOUT clobbering ['new']!
  hf = settleManualHfSearch(hf, manual.query, manual.resultSeq, manual.manualSeq, ['older-manual']);
  assert.equal(hf.searching, false, 'N-L01: Manual search button MUST NOT remain stuck disabled!');
  assert.deepEqual(hf.results, ['new'], 'N-L01: Superseded manual search MUST NOT overwrite newer refresh results!');

  // Counterexample B (F-L01): Automatic refresh starts -> user clicks Radar Clear -> late refresh settles -> stays null!
  const auto2 = startAutoHfRefresh(hf);
  hf = auto2.next;
  hf = clearHfSearchState(hf);
  hf = settleAutoHfRefresh(hf, auto2.query, auto2.resultSeq, ['stale']);
  assert.equal(hf.query, '');
  assert.equal(hf.results, null, 'F-L01: Cleared HF results MUST NEVER reappear after delayed refresh!');
  assert.equal(hf.searching, false);
}

console.log('CYCLE10_MAGNITUDE_SELECTORS_TEST_PASS (all executable assertions passed)');
