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
  formatInstallJobFeedback,
} = selectors;

// 1. F-L03: Exact Rust-parity loopback & endpoint backend classification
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

// 3. M-08 + M3 + F-M02: Atomic cross-instance snapshot & SSE reconciliation
const jobAIdle = { state: 'idle', percent: 0, step: '', message: '', instance_id: 'A', revision: 0 };
const jobADone = { state: 'done', percent: 100, step: 'ok', message: 'A', instance_id: 'A', revision: 5 };
const jobBIdle = { state: 'idle', percent: 0, step: '', message: '', instance_id: 'B', revision: 0 };
const jobBRun = { state: 'running', percent: 40, step: 'dl', message: 'B', instance_id: 'B', revision: 1 };
const jobBRunLowerPct = { state: 'running', percent: 10, step: 'dl', message: 'B', instance_id: 'B', revision: 1 };
const jobBDone = { state: 'done', percent: 100, step: 'ok', message: 'B', instance_id: 'B', revision: 2 };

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

{
  const prevB = { coder_model: 'B-model', install_job: jobBRun };
  const incomingA = { coder_model: 'A-model', install_job: jobADone };
  const rec = reconcileSetupSnapshot(prevB, incomingA, {
    staleSnapshot: true,
    retiredInstanceIds: new Set(['A']),
  });
  assert.equal(rec.accepted, false, 'F-M02: Stale cross-instance snapshot A MUST be rejected!');
  assert.equal(rec.shouldRefetch, true, 'F-M02: Rejected cross-instance snapshot MUST trigger refetch!');
  assert.equal(rec.next.coder_model, 'B-model', 'F-M02: MUST NEVER mix A-model with daemon B install_job!');
  assert.equal(rec.next.install_job.instance_id, 'B');
}
{
  const incomingA = { coder_model: 'A-model', install_job: jobAIdle };
  const rec = reconcileSetupSnapshot(null, incomingA, {
    pendingSseJob: jobBRun,
    staleSnapshot: true,
    retiredInstanceIds: new Set(),
  });
  assert.equal(rec.accepted, false);
  assert.equal(rec.next, null, 'F-M02: MUST NOT adopt daemon A settings over buffered daemon B SSE job!');
  assert.equal(rec.shouldRefetch, true);
}
{
  const r1 = reconcileSseInstallJob(jobBRun, jobADone, new Set(['A']));
  assert.equal(r1.accepted, false, 'F-M02: Retired daemon SSE event MUST NOT be accepted!');
  assert.equal(r1.merged.instance_id, 'B');

  const r2 = reconcileSseInstallJob(jobBDone, jobBRun, new Set(['A']));
  assert.equal(r2.accepted, false, 'F-M02: Lower-revision SSE event MUST NOT trigger terminal side effects!');

  const r3 = reconcileSseInstallJob(jobADone, jobBRun, new Set());
  assert.equal(r3.accepted, true);
  assert.equal(r3.retiredInstanceId, 'A');
}

// 4. F-M03 + L-04 + N-L01: Structured install feedback & superseded suppression
assert.equal(
  formatInstallJobFeedback(
    { state: 'done', percent: 100, step: '', message: 'stale', outcome_code: 'activation_superseded', model_name: 'slow-a' },
    'pt'
  ),
  ''
);
assert.equal(
  formatInstallJobFeedback(
    { state: 'done', percent: 100, step: '', message: 'stale', outcome_code: 'activation_superseded', model_name: 'slow-a' },
    'en'
  ),
  ''
);
const q4CfgEn = formatInstallJobFeedback(
  { state: 'done', percent: 100, step: '', message: '', outcome_code: 'qwen4_configured', model_name: 'Qwen4' },
  'en'
);
assert.ok(!/vram/i.test(q4CfgEn), `L5: qwen4_configured must stay hardware-neutral: ${q4CfgEn}`);
const magMissEn = formatInstallJobFeedback(
  { state: 'done', percent: 100, step: '', message: '', outcome_code: 'magnitude_model_missing', model_name: 'qwen3' },
  'en'
);
assert.ok(magMissEn.includes('magnitude pull'), `L-04: magnitude_model_missing must mention magnitude pull: ${magMissEn}`);

// 5. F-H02: Execute real `api.setupUninstallModel` & verify endpoint serialization
{
  const recorded = [];
  const prevFetch = globalThis.fetch;
  const prevWindow = globalThis.window;
  const prevLocalStorage = globalThis.localStorage;
  globalThis.window = { dispatchEvent: () => {} };
  globalThis.localStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
  globalThis.fetch = async (url, init) => {
    recorded.push({ url, method: init?.method, body: JSON.parse(init?.body || '{}') });
    const payload = { ok: true, removed: 'shared-coder:7b', freed_gb: 4.2, active_model: '', message: 'ok' };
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
  } finally {
    globalThis.fetch = prevFetch;
    globalThis.window = prevWindow;
    globalThis.localStorage = prevLocalStorage;
  }
  assert.equal(recorded.length, 2);
  assert.deepEqual(recorded[0].body, {
    model_id: 'shared-coder:7b',
    backend: 'ollama',
    endpoint: 'http://127.0.0.1:18080/Team/v1',
  });
  assert.deepEqual(recorded[1].body, {
    model_id: 'shared-coder:7b',
    backend: 'ollama',
  });
}

// 6. F-L01 + Wiring guards on committed components
{
  const explorerSrc = fs.readFileSync(path.join(__dirname, 'src/components/LocalModelExplorer.tsx'), 'utf8');
  assert.ok(explorerSrc.includes('function clearHfSearch()'));
  assert.ok(explorerSrc.includes('hfSearchSeqRef.current += 1'));
  assert.ok(explorerSrc.includes('hfHasResultsRef.current && hfQueryRef.current.trim() === q'));
  assert.ok(explorerSrc.includes('api.setupUninstallModel(id, backend, endpoint)'));
  assert.ok(explorerSrc.includes('m.target_endpoint'));
  assert.ok(explorerSrc.includes('if (feedback) onToast(feedback)'));

  const modalSrc = fs.readFileSync(path.join(__dirname, 'src/components/StudioSettingsModal.tsx'), 'utf8');
  assert.ok(modalSrc.includes('shouldResetRemoteConsent(coderEndpointInput, nextVal)'));
  assert.ok(
    !modalSrc.includes('function isLoopbackEndpointUrl(') &&
      !modalSrc.includes('function classifyEndpointToBackend(')
  );

  const appSrc = fs.readFileSync(path.join(__dirname, 'src/App.tsx'), 'utf8');
  assert.ok(appSrc.includes('reconcileSetupSnapshot('));
  assert.ok(appSrc.includes('reconcileSseInstallJob('));
}

console.log('CYCLE9_MAGNITUDE_SELECTORS_TEST_PASS (all assertions passed)');
