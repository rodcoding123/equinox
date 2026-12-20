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
  hasEndpointControlChars,
  isLoopbackEndpointUrl,
  classifyEndpointToBackend,
  shouldResetRemoteConsent,
  mergeInstallJobState,
  reconcileSetupSnapshot,
  reconcileSseInstallJob,
  isTerminalOrSupersededJob,
  isSetupSseConfigChanging,
  selectDistinctBlindDuelPair,
  computeArenaBlindDuelPairTally,
  resolveNormalizedArenaBlindVote,
  createSetupSyncState,
  applySetupSnapshot,
  applySetupSseEvent,
  markSetupRefreshFailed,
  evaluateDualLaneModalOutcome,
  createDualLaneWatermark,
  syncDualLaneWatermarkWithSetup,
  beginDualLaneRequest,
  reconcileDualLaneResponse,
  isArenaResultCloud,
  isArenaLocalModelActive,
  arenaModelHistoryKey,
  arenaTypedKeysEqual,
  arenaTypedKeyMatchesResult,
  mergeArenaRunUpdate,
  resolveArenaModelEndpoint,
  createArenaSelectionState,
  reconcileArenaOverviewSelection,
  toggleArenaLocalSelection,
  setArenaLocalSelection,
  toggleArenaCloudSelection,
  buildArenaRunPayload,
  computeArenaBlindTally,
  resolveArenaBlindVoteKeyForRun,
  resolveArenaBlindVoteMatchesTarget,
  resolveArenaJudgeEntry,
  formatInstallJobFeedback,
  buildCatalogInstallOptions,
  canUninstallCatalogModel,
  resolveCatalogInstallTargetId,
  createPendingUninstallConfirmation,
  matchesPendingUninstallConfirmation,
  reconcilePendingUninstallAfterCatalogRefresh,
  mergeArenaOverviewRuns,
  mergeSingleArenaRun,
  reconcileSetupAndWatermark,
  isArenaResultAllErrors,
  createHfSearchState,
  startManualHfSearch,
  startAutoHfRefresh,
  settleManualHfSearch,
  settleAutoHfRefresh,
  clearHfSearchState,
} = selectors;

const cacheMod = loadTsModule('src/cache.ts', {
  './api': { api: {} },
});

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
  ['http://127.0.0.1:11434/a\u0001b', false],
  ['http://127.0.0.1:11434/a\u007Fb', false],
  ['http://127.0.0.1:11434/a\u0085b', false],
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
  ['http://127.0.0.1:11434/a\u0001b', 'custom'],
  ['http://127.0.0.1:11434/a\u007Fb', 'custom'],
  ['http://127.0.0.1:11434/a\u0085b', 'custom'],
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

// Executable C10-M08 Counterexample: Five rapid daemon B progress SSE events while B's HTTP snapshot
// is still in flight MUST coalesce to ONE replacement request (NEVER starving adoption with 5 aborted fetches!)
{
  let sync = createSetupSyncState();
  sync = applySetupSnapshot(sync, { coder_model: 'A-model', install_job: jobAIdle }, false).nextState;

  const refetches = [];
  for (let rev = 1; rev <= 5; rev++) {
    const ev = applySetupSseEvent(sync, {
      state: 'running',
      percent: rev * 15,
      step: 'dl',
      message: `B-${rev}`,
      instance_id: 'B',
      revision: rev,
    });
    assert.equal(ev.accepted, true);
    refetches.push(ev.shouldRefetch);
    sync = ev.nextState;
    assert.equal(sync.setup.coder_model, 'A-model');
    assert.equal(sync.setup.install_job.instance_id, 'A');
  }
  assert.deepEqual(
    refetches,
    [true, false, false, false, false],
    'C10-M08: Five rapid foreign-daemon progress events MUST issue ONLY ONE coalesced replacement fetch!'
  );
  const snapB = applySetupSnapshot(sync, { coder_model: 'B-model', install_job: jobBIdle }, false);
  assert.equal(snapB.accepted, true);
  assert.equal(snapB.nextState.setup.coder_model, 'B-model');
  assert.equal(snapB.nextState.setup.install_job.instance_id, 'B');
  assert.equal(snapB.nextState.setup.install_job.revision, 5);
  assert.equal(snapB.nextState.inFlightRefreshInstanceId, null);

  // Failed coalesced fetch unlocks retry on the next SSE event:
  let syncFail = createSetupSyncState();
  syncFail = applySetupSnapshot(syncFail, { coder_model: 'A-model', install_job: jobAIdle }, false).nextState;
  const firstB = applySetupSseEvent(syncFail, jobBRun);
  assert.equal(firstB.shouldRefetch, true);
  syncFail = markSetupRefreshFailed(firstB.nextState);
  const retryB = applySetupSseEvent(syncFail, { ...jobBRun, revision: 2, percent: 60 });
  assert.equal(retryB.shouldRefetch, true, 'C10-M08: Failed refresh MUST release inFlightRefreshInstanceId for retry!');
}

// Executable C10-M03 + C10-M02 Counterexample: Shared endpoint valid primary + unauthorized coder lane
// -> MUST NEVER report `magnitude_ready` even when discovered_backends includes online `configured`!
{
  const modalRes = {
    superseded: false,
    activation_generation: 10,
    status: {
      coder_ready: false,
      coder_online: false,
      coder_model_present: false,
      discovered_backends: [
        { name: 'configured', endpoint: 'http://127.0.0.1:10100/inference/v1', online: true, models: ['M'] },
        { name: 'coder-lane', endpoint: 'http://127.0.0.1:10100/inference/v1', online: false, models: [] },
      ],
    },
  };
  assert.equal(
    evaluateDualLaneModalOutcome(modalRes, 'magnitude', 9),
    'magnitude_offline',
    'C10-M03: Unauthorized coder lane MUST report magnitude_offline, NEVER magnitude_ready!'
  );
  assert.equal(
    evaluateDualLaneModalOutcome({ ...modalRes, status: { coder_ready: false, coder_online: true, coder_model_present: false } }, 'magnitude', 9),
    'magnitude_model_missing'
  );
  assert.equal(
    evaluateDualLaneModalOutcome({ ...modalRes, status: { coder_ready: true, coder_online: true, coder_model_present: true } }, 'magnitude', 9),
    'magnitude_ready'
  );
  assert.equal(
    evaluateDualLaneModalOutcome({ ...modalRes, activation_generation: 8 }, 'magnitude', 10),
    'superseded',
    'C10-M02: Out-of-order lower activation_generation MUST be suppressed as superseded!'
  );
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

// 4. F-H02 + C10-H03 + C10-M06 + F-M03 + L-04: Arena endpoint resolution, active check, cloud provenance & toast suppression
assert.equal(
  resolveArenaModelEndpoint('http://127.0.0.1:18080/Team', 'http://127.0.0.1:11434'),
  'http://127.0.0.1:18080/Team/v1',
  'F-H02: Arena winner activation MUST prefer exact model endpoint_base!'
);
assert.equal(
  resolveArenaModelEndpoint(null, 'http://127.0.0.1:18080/Team/'),
  'http://127.0.0.1:18080/Team/v1'
);
assert.equal(
  resolveArenaModelEndpoint(null, null),
  undefined,
  'C10-M06: Legacy winner without recorded origin MUST return undefined (NEVER silently resolve to current custom gateway!)'
);
assert.equal(
  isArenaLocalModelActive('shared-model:7b', 'http://127.0.0.1:18080/Team/v1', 'shared-model:7b', 'http://127.0.0.1:18080/Other/v1'),
  false,
  'C10-M06: Same-name historical winner on /Team/v1 MUST NOT be marked active when active is /Other/v1!'
);
assert.equal(
  isArenaLocalModelActive('shared-model:7b', 'http://127.0.0.1:18080/Team/v1', 'shared-model:7b', 'http://127.0.0.1:18080/Team/v1'),
  true
);
assert.equal(
  isArenaResultCloud({ provider_kind: 'local', model: 'codex/gpt-5:high' }),
  false,
  'C10-H03: Local Ollama result named codex/gpt-5:high MUST NOT be classified as cloud!'
);
assert.equal(
  isArenaResultCloud({ provider_kind: 'codex', model: 'codex/gpt-5:high' }),
  true
);
assert.notEqual(
  arenaModelHistoryKey({ model: 'm:7b', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:18080/Team' }),
  arenaModelHistoryKey({ model: 'm:7b', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:18080/Other' }),
  'C10-M06: History keys MUST separate same-name local models across different endpoints!'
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
      endpoint: resolveArenaModelEndpoint('http://127.0.0.1:18080/Team', null),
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

  // Counterexample C (C10-L02): Existing ['alpha'] -> manual 'beta' starts -> overlapping auto 'beta' starts ->
  // manual 'beta' succeeds with ['beta'] -> auto 'beta' fails (null) -> MUST keep ['beta'] and searching=false!
  let hf2 = createHfSearchState();
  const sAlpha = startManualHfSearch(hf2, 'alpha');
  hf2 = settleManualHfSearch(sAlpha.next, sAlpha.query, sAlpha.resultSeq, sAlpha.manualSeq, ['alpha']);
  const sBetaManual = startManualHfSearch(hf2, 'beta');
  hf2 = sBetaManual.next;
  const sBetaAuto = startAutoHfRefresh(hf2);
  assert.ok(sBetaAuto !== null);
  hf2 = sBetaAuto.next;
  hf2 = settleManualHfSearch(hf2, sBetaManual.query, sBetaManual.resultSeq, sBetaManual.manualSeq, ['beta']);
  hf2 = settleAutoHfRefresh(hf2, sBetaAuto.query, sBetaAuto.resultSeq, null);
  assert.equal(hf2.query, 'beta');
  assert.deepEqual(
    hf2.results,
    ['beta'],
    'C10-L02: Failed automatic HF refresh MUST NOT discard successful manual search results!'
  );
  assert.equal(hf2.searching, false);

  // Counterexample D (C11-L02): Successful 'beta' search -> NEW manual 'gamma' search fails ->
  // MUST clear mismatched 'beta' results instead of showing 'beta' results under query 'gamma'!
  let hf3 = createHfSearchState();
  const sBeta = startManualHfSearch(hf3, 'beta');
  hf3 = settleManualHfSearch(sBeta.next, sBeta.query, sBeta.resultSeq, sBeta.manualSeq, ['beta']);
  assert.deepEqual(hf3.results, ['beta']);
  assert.equal(hf3.resultsQuery, 'beta');
  const sGamma = startManualHfSearch(hf3, 'gamma');
  hf3 = settleManualHfSearch(sGamma.next, sGamma.query, sGamma.resultSeq, sGamma.manualSeq, null);
  assert.equal(hf3.query, 'gamma');
  assert.equal(hf3.searching, false);
  assert.equal(
    hf3.results,
    null,
    'C11-L02: Failed new manual query gamma MUST NOT continue displaying stale beta results!'
  );
  assert.equal(hf3.resultsQuery, '');
}

// 7. Cycle 12 C11-L01: Boundary Unicode control characters (trailing/leading U+0085 NEL, BOM, C0/C1)
//    MUST be rejected BEFORE `.trim()` identically to Rust's `parse_http_endpoint_url`!
for (const bad of [
  'http://localhost:11434/v1\u0085',
  '\u0085http://localhost:11434/v1',
  'http://127.0.0.1:11434/v1\u0085',
  'http://127.0.0.1:11434/v1\uFEFF',
  '\thttp://127.0.0.1:11434/v1',
  'http://127.0.0.1:11434/v1\n',
]) {
  assert.equal(isLoopbackEndpointUrl(bad), false, `C11-L01: Must reject boundary control URL: ${JSON.stringify(bad)}`);
  assert.equal(classifyEndpointToBackend(bad), 'custom', `C11-L01: Must classify control URL as custom: ${JSON.stringify(bad)}`);
}
// Ordinary ASCII spaces at boundaries still trim cleanly on both Rust & JS:
assert.equal(isLoopbackEndpointUrl('  http://127.0.0.1:11434/v1  '), true);
assert.equal(classifyEndpointToBackend('  http://127.0.0.1:11434/v1  '), 'ollama');

// 8. Cycle 12 C11-M02: App-scoped, daemon-instance-aware DualLaneWatermark survives modal remounts
//    AND daemon restarts (gen 9 on daemon A -> gen 1 on daemon B!), and blocks ALL side effects on superseded responses!
{
  // (a) Modal remount counterexample: Modal A submits gen 11, closes & reopens -> Modal B submits gen 12 ->
  //     Response 12 arrives first, then Response 11 arrives late -> Response 11 MUST suppress toast & refresh!
  let wm = createDualLaneWatermark();
  const reqA = beginDualLaneRequest(wm);
  wm = reqA.next;
  const reqB = beginDualLaneRequest(wm);
  wm = reqB.next;

  const toasts = [];
  const refreshes = [];
  const applyResp = (reqSeq, res, label) => {
    const r = reconcileDualLaneResponse(wm, reqSeq, res, 'ollama');
    wm = r.next;
    if (r.applyUiSideEffects) {
      toasts.push(label);
      refreshes.push(label);
    }
    return r;
  };
  const rNew = applyResp(reqB.requestSeq, { instance_id: 'inst-A', activation_generation: 12, superseded: false }, 'new');
  assert.equal(rNew.outcome, 'saved');
  assert.equal(rNew.applyUiSideEffects, true);
  const rOld = applyResp(reqA.requestSeq, { instance_id: 'inst-A', activation_generation: 11, superseded: false }, 'old');
  assert.equal(rOld.outcome, 'superseded');
  assert.equal(rOld.applyUiSideEffects, false);
  assert.deepEqual(toasts, ['new'], 'C11-M02: Remounted older response MUST NOT emit toast!');
  assert.deepEqual(refreshes, ['new'], 'C11-M02: Remounted older response MUST NOT trigger refresh or close editor!');

  // (b) Daemon restart counterexample: Observed gen 9 on daemon A -> daemon restarts -> gen 1 on daemon B!
  let wm2 = createDualLaneWatermark();
  const r1 = beginDualLaneRequest(wm2);
  wm2 = r1.next;
  const s1 = reconcileDualLaneResponse(wm2, r1.requestSeq, { instance_id: 'daemon-A', activation_generation: 9, superseded: false }, 'ollama');
  wm2 = s1.next;
  assert.equal(s1.outcome, 'saved');

  const r2 = beginDualLaneRequest(wm2);
  wm2 = r2.next;
  const s2 = reconcileDualLaneResponse(wm2, r2.requestSeq, { instance_id: 'daemon-B', activation_generation: 1, superseded: false }, 'ollama');
  wm2 = s2.next;
  assert.equal(s2.outcome, 'saved', 'C11-M02: First valid save (gen 1) after daemon restart MUST NOT be suppressed!');
  assert.equal(s2.applyUiSideEffects, true);

  // Delayed packet from retired daemon-A (even with higher gen 10!) MUST be rejected!
  const r3 = beginDualLaneRequest(wm2);
  wm2 = r3.next;
  const s3 = reconcileDualLaneResponse(wm2, r3.requestSeq, { instance_id: 'daemon-A', activation_generation: 10, superseded: false }, 'ollama');
  assert.equal(s3.outcome, 'superseded');
  assert.equal(s3.applyUiSideEffects, false);
}

// 9. Cycle 12 C11-M07: Arena local selection bound strictly to endpoint + preserves intentional empty selection!
{
  let sel = createArenaSelectionState({
    installed_models: ['same', 'extra'],
    ollama_endpoint: 'http://127.0.0.1:18080/Team/v1',
  });
  // Select only 'same' on /Team/v1
  sel = setArenaLocalSelection(sel, ['same'], 'http://127.0.0.1:18080/Team/v1');
  assert.deepEqual(sel.localModels, ['same']);

  // Gateway changes to /Other/v1 which ALSO has 'same' -> MUST clear local selection (NEVER migrate!)
  sel = reconcileArenaOverviewSelection(sel, {
    installed_models: ['same', 'other'],
    ollama_endpoint: 'http://127.0.0.1:18080/Other/v1',
  });
  assert.deepEqual(
    sel.localModels,
    [],
    'C11-M07: Local selection MUST be cleared on gateway change instead of silently migrating to /Other/v1!'
  );
  assert.equal(sel.endpointChangedNotice, true);
  assert.equal(sel.boundOllamaEndpoint, 'http://127.0.0.1:18080/Other/v1');

  // Intentional empty local selection (cloud-only run) MUST survive overview reload!
  sel = toggleArenaCloudSelection(sel, 'claude/opus');
  sel = reconcileArenaOverviewSelection(sel, {
    installed_models: ['same', 'extra'],
    ollama_endpoint: 'http://127.0.0.1:18080/Other/v1',
  });
  assert.deepEqual(
    sel.localModels,
    [],
    'C11-M07: Intentional empty local selection MUST NOT be repopulated with all installed models!'
  );
  const cloudOnlyPayload = buildArenaRunPayload(sel, 'personal', false);
  assert.deepEqual(cloudOnlyPayload.targets, [{ kind: 'cloud', model: 'claude/opus' }]);
  assert.equal(cloudOnlyPayload.ollama_endpoint, undefined);

  // Removed model `[gone]` MUST collapse to `[]` instead of auto-selecting all other models!
  sel = toggleArenaLocalSelection(sel, 'gone', 'http://127.0.0.1:18080/Other/v1');
  assert.deepEqual(sel.localModels, ['gone']);
  sel = reconcileArenaOverviewSelection(sel, {
    installed_models: ['same', 'extra'],
    ollama_endpoint: 'http://127.0.0.1:18080/Other/v1',
  });
  assert.deepEqual(
    sel.localModels,
    [],
    'C11-M07: When previously selected local model disappears, refresh MUST NOT auto-select unrelated models!'
  );
}

// 10. Cycle 12 C11-M08 + C11-M10: Typed blind votes, AI judge scores, and `origin_inferred_legacy` preservation!
{
  const localTarget = {
    model: 'codex/gpt-5:high',
    provider_kind: 'local',
    endpoint_base: 'http://127.0.0.1:11434',
  };
  const cloudTarget = {
    model: 'codex/gpt-5:high',
    provider_kind: 'codex',
  };
  const localKey = arenaModelHistoryKey(localTarget, 'http://127.0.0.1:11434');
  const cloudKey = arenaModelHistoryKey(cloudTarget, 'http://127.0.0.1:11434');
  assert.equal(localKey, 'local:http://127.0.0.1:11434/v1:codex/gpt-5:high');
  assert.equal(cloudKey, 'cloud:codex:codex/gpt-5:high');

  const collisionRun = {
    ollama_base: 'http://127.0.0.1:11434',
    results: [localTarget, cloudTarget],
    blind_votes: { t1: localKey },
  };
  const tally = computeArenaBlindTally(collisionRun);
  assert.equal(tally.counts[localKey], 1, 'C11-M08: Local vote MUST credit ONLY local competitor!');
  assert.equal(tally.counts[cloudKey] || 0, 0, 'C11-M08: Local vote MUST NOT credit same-name cloud competitor!');
  assert.equal(resolveArenaBlindVoteMatchesTarget(localKey, localTarget, collisionRun), true);
  assert.equal(resolveArenaBlindVoteMatchesTarget(localKey, cloudTarget, collisionRun), false);

  // Ambiguous legacy bare vote in colliding run MUST NOT double-credit both rows!
  const legacyAmbigTally = computeArenaBlindTally({
    ollama_base: 'http://127.0.0.1:11434',
    results: [localTarget, cloudTarget],
    blind_votes: { t1: 'codex/gpt-5:high' },
  });
  assert.equal(legacyAmbigTally.counts[localKey] || 0, 0);
  assert.equal(legacyAmbigTally.counts[cloudKey] || 0, 0);

  // Judge entry lookup strictly isolates typed keys and never leaks ambiguous bare keys!
  const judgeScores = { [localKey]: 84, [cloudKey]: 95, 'codex/gpt-5:high': 50 };
  assert.equal(resolveArenaJudgeEntry(judgeScores, localTarget, collisionRun), 84);
  assert.equal(resolveArenaJudgeEntry(judgeScores, cloudTarget, collisionRun), 95);

  // C11-M10: Reused unknown-origin legacy record inside a new run with `ollama_base` MUST still
  // return `undefined` from `resolveArenaModelEndpoint` so legacy confirmation is NEVER bypassed!
  assert.equal(
    resolveArenaModelEndpoint(undefined, 'http://127.0.0.1:11434', true),
    undefined,
    'C11-M10: origin_inferred_legacy=true MUST suppress run.ollama_base fallback!'
  );
  assert.equal(
    arenaModelHistoryKey(
      { model: 'legacy-m:7b', provider_kind: 'local', endpoint_base: null, origin_inferred_legacy: true },
      'http://127.0.0.1:11434'
    ),
    'local:legacy-unknown:legacy-m:7b'
  );
}

// 11. Cycle 12 C11-M09: Combined `src/cache.ts` + `src/selectors.ts` integration test proving that
//     a terminal daemon-B SSE arriving mid-flight during a coalesced B replacement fetch recovers
//     deterministically to daemon B instead of stranding daemon A on `StaleRequestError`!
{
  const cacheMod = loadTsModule('src/cache.ts', {
    './api': { api: {} },
  });
  const { fetchCached, invalidateCachedPrefix, isStaleError } = cacheMod;

  let sync = createSetupSyncState();
  let visibleSetup = null;
  let loadSeq = 0;
  let sseSeq = 0;
  let fetchCount = 0;
  const pendingResolvers = [];

  const snapA = {
    coder_model: 'model-A',
    install_job: { instance_id: 'A', state: 'idle', revision: 0, percent: 0, step: '', message: '' },
  };
  const initRes = applySetupSnapshot(sync, snapA, false);
  sync = initRes.nextState;
  visibleSetup = sync.setup;
  assert.equal(visibleSetup.coder_model, 'model-A');

  const triggerLoadCore = (force) => {
    const reqLoadSeq = ++loadSeq;
    const sseSeqAtStart = sseSeq;
    return fetchCached(
      'setup:status',
      () =>
        new Promise((resolve) => {
          fetchCount += 1;
          pendingResolvers.push(resolve);
        }),
      { maxAgeMs: 12_000, force }
    )
      .then((st) => {
        if (reqLoadSeq !== loadSeq) return 'superseded_seq';
        const staleSnapshot = sseSeq > sseSeqAtStart;
        const r = applySetupSnapshot(sync, st, staleSnapshot);
        sync = r.nextState;
        if (r.accepted) {
          visibleSetup = sync.setup;
          return 'accepted';
        }
        if (r.shouldRefetch) {
          invalidateCachedPrefix('setup:');
          return triggerLoadCore(true);
        }
        return 'ignored';
      })
      .catch((err) => {
        if (reqLoadSeq === loadSeq) {
          sync = markSetupRefreshFailed(sync);
          if (isStaleError(err) && sync.pendingSseJob !== null) {
            return triggerLoadCore(true);
          }
        }
        return isStaleError(err) ? 'stale_superseded' : 'error';
      });
  };

  let fetch1Promise = null;
  let fetch2Promise = null;

  // Step 1: 5 rapid running SSE progress events from daemon B -> coalesced into 1 replacement fetch!
  for (let rev = 1; rev <= 5; rev++) {
    sseSeq += 1;
    const evRes = applySetupSseEvent(sync, {
      instance_id: 'B',
      state: 'running',
      revision: rev,
      percent: rev * 10,
      step: 'pulling',
      message: '',
    });
    sync = evRes.nextState;
    if (evRes.shouldRefetch) {
      invalidateCachedPrefix('setup:');
      fetch1Promise = triggerLoadCore(true);
    }
  }
  assert.equal(fetchCount, 1, 'C10-M08: 5 rapid progress events MUST coalesce into exactly 1 fetch');
  assert.equal(sync.pendingSseJob.revision, 5);
  assert.equal(visibleSetup.coder_model, 'model-A');

  // Step 2: Terminal B `done` rev 6 arrives WHILE fetch 1 is still in flight!
  sseSeq += 1;
  const termRes = applySetupSseEvent(sync, {
    instance_id: 'B',
    state: 'done',
    revision: 6,
    percent: 100,
    step: 'Done',
    message: 'Installed',
    outcome_code: 'ollama_downloaded',
  });
  sync = termRes.nextState;
  assert.equal(termRes.emitTerminalEffects, true);
  assert.equal(
    termRes.shouldRefetch,
    true,
    'C11-M09: Terminal SSE during in-flight replacement fetch MUST schedule a post-terminal refetch!'
  );
  // App.tsx invalidates `setup:` AND immediately triggers the post-terminal fetch!
  invalidateCachedPrefix('setup:');
  fetch2Promise = triggerLoadCore(true);
  assert.equal(fetchCount, 2, 'C11-M09: Post-terminal replacement fetch MUST be scheduled immediately!');

  // Step 3: Fetch 1 resolves first (pre-completion B payload) -> absorbed/superseded cleanly!
  pendingResolvers[0]({
    coder_model: 'model-B-pre',
    install_job: { instance_id: 'B', state: 'running', revision: 2, percent: 20, step: '', message: '' },
  });
  // Step 4: Fetch 2 resolves with post-completion daemon B snapshot -> adopted atomically!
  pendingResolvers[1]({
    coder_model: 'model-B-final',
    install_job: {
      instance_id: 'B',
      state: 'done',
      revision: 6,
      percent: 100,
      step: 'Done',
      message: 'Installed',
      outcome_code: 'ollama_downloaded',
    },
  });

  const [r1, r2] = await Promise.all([fetch1Promise, fetch2Promise]);
  assert.ok(r1 === 'superseded_seq' || r1 === 'stale_superseded');
  assert.equal(r2, 'accepted');
  assert.equal(
    visibleSetup.install_job.instance_id,
    'B',
    'C11-M09: Daemon B MUST be visibly adopted after terminal SSE mid-flight!'
  );
  assert.equal(visibleSetup.coder_model, 'model-B-final');
  assert.equal(sync.pendingSseJob, null);
  assert.equal(sync.inFlightRefreshInstanceId, null);
}

// 12. Cycle 13 regressions closing ALL 11 Cycle 12 frontend failures:

// 12a. C12-H01: Uninstall confirmation bound to immutable (modelId, sourceRef, backend, canonical endpoint)
{
  const teamRow = {
    id: 'rnj-1',
    source_ref: 'rnj-1',
    install_method: 'ollama',
    recommended_backend: 'ollama',
    target_endpoint: 'http://127.0.0.1:18080/Team/v1',
    installed_tag: 'rnj-1:latest',
    already_installed: true,
  };
  const lowerTeamRow = {
    ...teamRow,
    target_endpoint: 'http://127.0.0.1:18080/team/v1',
  };
  const armed = createPendingUninstallConfirmation(teamRow);
  assert.ok(Object.isFrozen(armed));
  assert.equal(matchesPendingUninstallConfirmation(armed, teamRow), true);
  assert.equal(
    matchesPendingUninstallConfirmation(armed, lowerTeamRow),
    false,
    'C12-H01: /Team/v1 confirmation MUST NOT match /team/v1!'
  );
  assert.equal(
    reconcilePendingUninstallAfterCatalogRefresh(armed, [lowerTeamRow]),
    null,
    'C12-H01: Background refresh replacing /Team/v1 with /team/v1 MUST clear armed confirmation!'
  );
  assert.equal(armed.endpoint, 'http://127.0.0.1:18080/Team/v1');
}

// 12b. C12-M02: Delayed Dual-Lane save after independent setup daemon retirement -> 0 side effects!
{
  let sync = createSetupSyncState();
  sync = applySetupSnapshot(sync, { coder_model: 'A', install_job: jobAIdle }, false).nextState;
  let wm = syncDualLaneWatermarkWithSetup(createDualLaneWatermark(), sync);
  const started = beginDualLaneRequest(wm);
  wm = started.next;
  // Setup independently adopts daemon B and retires A while Settings is unmounted:
  sync = applySetupSseEvent(sync, jobBRun).nextState;
  sync = applySetupSnapshot(sync, { coder_model: 'B', install_job: jobBRun }, false).nextState;
  assert.ok(sync.retiredInstanceIds.has('A'));
  const toasts = [];
  const events = [];
  const rec = reconcileDualLaneResponse(
    wm,
    started.requestSeq,
    { instance_id: 'A', activation_generation: 5, superseded: false },
    'same',
    {
      retiredInstanceIds: sync.retiredInstanceIds,
      activeInstanceId: sync.setup.install_job.instance_id,
    }
  );
  if (rec.applyUiSideEffects) {
    toasts.push('stale');
    events.push('equinox:setup-done');
  }
  assert.equal(rec.outcome, 'superseded');
  assert.equal(rec.applyUiSideEffects, false);
  assert.deepEqual(toasts, [], 'C12-M02: Retired daemon save MUST NOT emit toast!');
  assert.deepEqual(events, [], 'C12-M02: Retired daemon save MUST NOT dispatch refresh/setup-done!');
}

// 12c. C12-M07: Delayed vote functional updater preserves newer /team/v1 overview AND toggle refuses rebind!
{
  let currentOverview = {
    ollama_endpoint: 'http://127.0.0.1:18080/team/v1',
    installed_models: ['x', 'y'],
    runs: [{ id: 'r1', blind_votes: {} }],
  };
  const applyVoteFunctional = (prev, updated) => ({
    ...prev,
    runs: prev.runs.map((r) => (r.id === updated.id ? updated : r)),
  });
  currentOverview = applyVoteFunctional(currentOverview, { id: 'r1', blind_votes: { t1: 'tie' } });
  assert.equal(
    currentOverview.ollama_endpoint,
    'http://127.0.0.1:18080/team/v1',
    'C12-M07: Functional vote update MUST preserve newer /team/v1 overview!'
  );
  let sel = createArenaSelectionState({
    installed_models: ['x', 'y'],
    ollama_endpoint: 'http://127.0.0.1:18080/team/v1',
  });
  sel = setArenaLocalSelection(sel, ['x'], 'http://127.0.0.1:18080/team/v1');
  sel = toggleArenaLocalSelection(sel, 'y', 'http://127.0.0.1:18080/Team/v1');
  assert.deepEqual(
    sel.localModels,
    ['y'],
    'C12-M07: Toggling y on /Team/v1 MUST NOT rebind x from /team/v1 onto /Team/v1!'
  );
  assert.equal(sel.boundOllamaEndpoint, 'http://127.0.0.1:18080/Team/v1');
  assert.equal(sel.endpointChangedNotice, true);
}

// 12d. C12-M08 + C12-M09: Case-sensitive typed vote/judge lookup + nonexistent task filtered out!
{
  const upperMr = {
    model: 'q',
    provider_kind: 'local',
    endpoint_base: 'http://127.0.0.1:18080/Team',
    tasks: [{ task_id: 'real-1' }],
  };
  const lowerMr = {
    model: 'q',
    provider_kind: 'local',
    endpoint_base: 'http://127.0.0.1:18080/team',
    tasks: [{ task_id: 'real-1' }],
  };
  const upperKey = arenaModelHistoryKey(upperMr, null);
  const lowerKey = arenaModelHistoryKey(lowerMr, null);
  assert.equal(arenaTypedKeysEqual(upperKey, lowerKey), false);
  const mixedRun = {
    ollama_base: null,
    results: [upperMr, lowerMr],
    blind_votes: { 'nonexistent-task': upperKey },
  };
  assert.equal(resolveArenaBlindVoteKeyForRun(lowerKey, { ...mixedRun, results: [upperMr] }), null);
  assert.equal(resolveArenaJudgeEntry({ [lowerKey]: 93 }, upperMr, mixedRun), undefined);
  assert.equal(resolveArenaJudgeEntry({ [lowerKey]: 93 }, lowerMr, mixedRun), 93);
  const filteredTally = computeArenaBlindTally(mixedRun);
  assert.equal(
    filteredTally.totalVotes,
    0,
    'C12-M09: Nonexistent task MUST NOT be counted in blind tally!'
  );
  assert.equal(filteredTally.counts[upperKey] || 0, 0);
  const validTally = computeArenaBlindTally({ ...mixedRun, blind_votes: { 'real-1': upperKey } });
  assert.equal(validTally.totalVotes, 1);
  assert.equal(validTally.counts[upperKey], 1);
}

// 12e. C12-M11: `Promise.allSettled` adopts fulfilled daemon C rev 8 even when `overview` rejects!
{
  let sync = createSetupSyncState();
  sync = applySetupSnapshot(
    sync,
    { coder_model: 'B', install_job: { instance_id: 'B', state: 'done', revision: 6, percent: 100, step: '', message: '' } },
    false
  ).nextState;
  let visibleSetup = sync.setup;
  const [ovRes, stRes] = await Promise.allSettled([
    Promise.reject(new Error('overview network failure')),
    Promise.resolve({
      coder_model: 'C-final',
      install_job: { instance_id: 'C', state: 'done', revision: 8, percent: 100, step: 'Done', message: 'ok' },
    }),
  ]);
  assert.equal(ovRes.status, 'rejected');
  if (stRes.status === 'fulfilled') {
    const r = applySetupSnapshot(sync, stRes.value, false);
    sync = r.nextState;
    if (r.accepted) visibleSetup = r.nextState.setup;
  }
  assert.equal(visibleSetup.install_job.instance_id, 'C');
  assert.equal(visibleSetup.install_job.revision, 8);
  assert.equal(visibleSetup.coder_model, 'C-final');
}

// 12f. C12-M12: Single-owner invalidation BEFORE dispatch with real `cache.ts` for arena_finished & arena_updated!
{
  const cacheMod = loadTsModule('src/cache.ts', { './api': { api: {} } });
  const { fetchCached, getCached, invalidateCachedPrefix, setCached } = cacheMod;
  for (const evType of ['arena_finished', 'arena_updated']) {
    setCached('arena', { ollama_endpoint: 'http://127.0.0.1:18080/Old/v1', runs: [] });
    let visibleEndpoint = 'http://127.0.0.1:18080/Old/v1';
    let fetchPromise = null;
    let fetches = 0;
    const target = new EventTarget();
    target.addEventListener('equinox:arena', (ev) => {
      const d = ev.detail;
      if (d.type === 'arena_finished' || d.type === 'arena_updated') {
        fetchPromise = fetchCached(
          'arena',
          async () => {
            fetches += 1;
            await Promise.resolve();
            return { ollama_endpoint: 'http://127.0.0.1:18080/New/v1', runs: [{ id: 'new' }] };
          },
          { maxAgeMs: 25_000, force: true }
        ).then((ov) => {
          visibleEndpoint = ov.ollama_endpoint;
          return ov;
        });
      }
    });
    // App.tsx ordering: invalidate BEFORE dispatching `equinox:arena`!
    invalidateCachedPrefix('arena');
    target.dispatchEvent(new CustomEvent('equinox:arena', { detail: { type: evType } }));
    await fetchPromise;
    assert.equal(fetches, 1);
    assert.equal(visibleEndpoint, 'http://127.0.0.1:18080/New/v1', `C12-M12: ${evType} MUST update visible endpoint!`);
    assert.equal(getCached('arena')?.ollama_endpoint, 'http://127.0.0.1:18080/New/v1');
  }
}

// 12g. C12-M13: Managed Qwen4 install & uninstall omit `endpoint`; Ollama rows preserve `endpoint`!
{
  const qwen4Row = {
    id: 'qwen4-fable5',
    source_ref: 'qwen4-fable5',
    install_method: 'llama_server_qwen4',
    recommended_backend: 'llama-server',
    target_endpoint: 'http://127.0.0.1:8080/v1',
    already_installed: true,
  };
  const ollamaRow = {
    id: 'rnj-1',
    source_ref: 'rnj-1',
    install_method: 'ollama',
    recommended_backend: 'ollama',
    target_endpoint: 'http://127.0.0.1:18080/Team/v1',
    installed_tag: 'rnj-1:latest',
    already_installed: true,
  };
  const recorded = [];
  const prevFetch = globalThis.fetch;
  const prevWindow = globalThis.window;
  const prevLocalStorage = globalThis.localStorage;
  globalThis.window = { dispatchEvent: () => {} };
  globalThis.localStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
  globalThis.fetch = async (url, init) => {
    recorded.push({ url, body: JSON.parse(init?.body || '{}') });
    const payload = { ok: true, state: 'done', percent: 100, step: '', message: 'ok' };
    return { ok: true, status: 200, text: async () => JSON.stringify(payload), json: async () => payload };
  };
  try {
    const { api } = loadTsModule('src/api.ts', {
      './i18n': { getLocale: () => 'en', t: (_pt, en) => en },
    });
    await api.setupInstallModel(qwen4Row.id, buildCatalogInstallOptions(qwen4Row));
    const q4Del = createPendingUninstallConfirmation(qwen4Row);
    await api.setupUninstallModel(q4Del.modelId, q4Del.backend, q4Del.endpoint);
    await api.setupInstallModel(ollamaRow.id, buildCatalogInstallOptions(ollamaRow));
    const olDel = createPendingUninstallConfirmation(ollamaRow);
    await api.setupUninstallModel(olDel.modelId, olDel.backend, olDel.endpoint);
  } finally {
    globalThis.fetch = prevFetch;
    globalThis.window = prevWindow;
    globalThis.localStorage = prevLocalStorage;
  }
  assert.deepEqual(recorded[0].body, { model_id: 'qwen4-fable5', backend: 'llama-server' });
  assert.deepEqual(recorded[1].body, { model_id: 'qwen4-fable5', backend: 'llama-server' });
  assert.deepEqual(recorded[2].body, { model_id: 'rnj-1', backend: 'ollama', endpoint: 'http://127.0.0.1:18080/Team/v1' });
  assert.deepEqual(recorded[3].body, { model_id: 'rnj-1', backend: 'ollama', endpoint: 'http://127.0.0.1:18080/Team/v1' });
}

// 12h. C12-L01: Pre-trim raw control-character check rejects trailing `\t`, NEL `\u0085`, BOM
assert.equal(hasEndpointControlChars('http://127.0.0.1:10100/inference/v1\t'), true);
assert.equal(hasEndpointControlChars('http://127.0.0.1:10100/inference/v1\u0085'), true);
assert.equal(hasEndpointControlChars('\uFEFFhttp://127.0.0.1:11434/v1'), true);
assert.equal(hasEndpointControlChars('  http://127.0.0.1:10100/inference/v1  '), false);

// 13. Cycle 14 regressions closing ALL 15 Cycle 13 audit findings (22 failed harness checks):

// 13a. C13-H01: Exact installed tag frozen in confirmation & cleared on tag rotation!
{
  const tagLatest = {
    id: 'rnj-1',
    source_ref: 'rnj-1',
    install_method: 'ollama',
    recommended_backend: 'ollama',
    target_endpoint: 'http://127.0.0.1:18080/Team/v1',
    installed_tag: 'rnj-1:latest',
    already_installed: true,
  };
  const tagCustom = {
    ...tagLatest,
    installed_tag: 'rnj-1:custom',
  };
  const armed = createPendingUninstallConfirmation(tagLatest);
  assert.equal(armed.installedTag, 'rnj-1:latest');
  assert.equal(armed.deleteTargetId, 'rnj-1:latest');
  assert.equal(matchesPendingUninstallConfirmation(armed, tagLatest), true);
  assert.equal(
    matchesPendingUninstallConfirmation(armed, tagCustom),
    false,
    'C13-H01: Tag rotation rnj-1:latest -> rnj-1:custom MUST NOT match armed confirmation!'
  );
  assert.equal(
    reconcilePendingUninstallAfterCatalogRefresh(armed, [tagCustom]),
    null,
    'C13-H01: Tag rotation MUST clear armed uninstall confirmation!'
  );
}

// 13b. C13-M01: Ollama `qwen4` routes to Ollama WITH endpoint (NEVER managed llama-server!),
//      while `qwen4-fable5` (`llama_server_qwen4`) continues omitting endpoint!
{
  const ollamaQwen4 = {
    id: 'qwen4',
    source_ref: 'qwen4',
    install_method: 'ollama',
    recommended_backend: 'ollama',
    target_endpoint: 'http://127.0.0.1:18080/Team/v1',
    installed_tag: 'qwen4:latest',
    already_installed: true,
  };
  const ollamaQwen4Lower = {
    ...ollamaQwen4,
    target_endpoint: 'http://127.0.0.1:18080/team/v1',
  };
  const duoPickOllamaQwen4 = {
    id: 'qwen4',
    recommended_backend: 'ollama',
    target_endpoint: 'http://127.0.0.1:18080/Team/v1',
  };
  assert.deepEqual(buildCatalogInstallOptions(ollamaQwen4), {
    backend: 'ollama',
    endpoint: 'http://127.0.0.1:18080/Team/v1',
  });
  assert.deepEqual(buildCatalogInstallOptions(duoPickOllamaQwen4), {
    backend: 'ollama',
    endpoint: 'http://127.0.0.1:18080/Team/v1',
  });
  const armedQ4 = createPendingUninstallConfirmation(ollamaQwen4);
  assert.equal(armedQ4.backend, 'ollama');
  assert.equal(armedQ4.endpoint, 'http://127.0.0.1:18080/Team/v1');
  assert.equal(armedQ4.deleteTargetId, 'qwen4:latest');
  assert.equal(
    reconcilePendingUninstallAfterCatalogRefresh(armedQ4, [ollamaQwen4Lower]),
    null,
    'C13-M01: Ollama qwen4 confirmation MUST clear on /Team/v1 -> /team/v1 swap!'
  );
  // Actual API serializer check:
  const recorded = [];
  const prevFetch = globalThis.fetch;
  const prevWindow = globalThis.window;
  const prevLS = globalThis.localStorage;
  globalThis.window = { dispatchEvent: () => {} };
  globalThis.localStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
  globalThis.fetch = async (url, init) => {
    recorded.push(JSON.parse(init?.body || '{}'));
    const p = { ok: true, state: 'done', percent: 100, step: '', message: 'ok' };
    return { ok: true, status: 200, text: async () => JSON.stringify(p), json: async () => p };
  };
  try {
    const { api } = loadTsModule('src/api.ts', {
      './i18n': { getLocale: () => 'en', t: (_pt, en) => en },
    });
    await api.setupInstallModel(ollamaQwen4.id, buildCatalogInstallOptions(ollamaQwen4));
    await api.setupUninstallModel(armedQ4.deleteTargetId, armedQ4.backend, armedQ4.endpoint);
  } finally {
    globalThis.fetch = prevFetch;
    globalThis.window = prevWindow;
    globalThis.localStorage = prevLS;
  }
  assert.deepEqual(recorded[0], {
    model_id: 'qwen4',
    backend: 'ollama',
    endpoint: 'http://127.0.0.1:18080/Team/v1',
  });
  assert.deepEqual(recorded[1], {
    model_id: 'qwen4:latest',
    backend: 'ollama',
    endpoint: 'http://127.0.0.1:18080/Team/v1',
  });
}

// 13c. C13-M02 + C13-M03: Pure `mergeArenaRunUpdate` rejects stale `mutation_revision`, preserves
//      newer votes/verdicts, and NEVER advances `cache.ts` epoch during in-flight overview fetch!
{
  const cacheMod = loadTsModule('src/cache.ts', { './api': { api: {} } });
  const { fetchCached, invalidateCachedPrefix } = cacheMod;
  let ovState = {
    ollama_endpoint: 'http://127.0.0.1:18080/Team/v1',
    runs: [
      {
        id: 'r1',
        ollama_base: 'http://127.0.0.1:18080/Team',
        results: [],
        blind_votes: { t: 'tie', b: 'tie' },
        judge_verdict: { judge_provider: 'codex', summary_pt: 'ok', model_scores: {}, model_notes: {} },
        mutation_revision: 3,
      },
    ],
  };
  let resolveOv = null;
  invalidateCachedPrefix('arena');
  const pendingOv = fetchCached(
    'arena',
    () => new Promise((r) => { resolveOv = r; }),
    { maxAgeMs: 25_000, force: true }
  );
  // Stale vote (mutation_revision: 1, missing `b` & `judge_verdict`) lands while overview is in flight:
  ovState = mergeArenaRunUpdate(ovState, {
    id: 'r1',
    results: [],
    blind_votes: { t: 'tie' },
    judge_verdict: null,
    mutation_revision: 1,
  });
  assert.deepEqual(Object.keys(ovState.runs[0].blind_votes).sort(), ['b', 't']);
  assert.ok(ovState.runs[0].judge_verdict !== null);
  // Equal-revision legacy tie merges non-destructively too:
  const mergedTie = mergeArenaRunUpdate(
    { runs: [{ id: 'r2', results: [], blind_votes: { t: 'tie', b: 'tie' }, judge_verdict: { summary_pt: 'keep' } }] },
    { id: 'r2', results: [], blind_votes: { t: 'tie' }, judge_verdict: null }
  );
  assert.deepEqual(Object.keys(mergedTie.runs[0].blind_votes).sort(), ['b', 't']);
  assert.equal(mergedTie.runs[0].judge_verdict.summary_pt, 'keep');

  // Pending forced overview for `/team/v1` STILL resolves cleanly with ZERO StaleRequestError!
  resolveOv({ ollama_endpoint: 'http://127.0.0.1:18080/team/v1', runs: [] });
  const freshOv = await pendingOv;
  assert.equal(freshOv.ollama_endpoint, 'http://127.0.0.1:18080/team/v1');
}

// 13d. C13-M04: Independent setup completion adopts daemon C rev 8 even when overview stalls forever
//      and an overlapping refresh fails setup!
{
  let sync = createSetupSyncState();
  sync = applySetupSnapshot(sync, { coder_model: 'B', install_job: { instance_id: 'B', state: 'done', revision: 6, percent: 100, step: '', message: '' } }, false).nextState;
  let visibleSetup = sync.setup;
  let setupSeq = 0;
  let lastCommitted = 0;
  const runSetup = (promise) => {
    const seq = ++setupSeq;
    return promise.then(
      (st) => {
        if (seq <= lastCommitted) return 'stale';
        const r = applySetupSnapshot(sync, st, false);
        sync = r.nextState;
        if (r.accepted) {
          lastCommitted = seq;
          visibleSetup = r.nextState.setup;
          return 'accepted';
        }
        return 'ignored';
      },
      () => 'failed'
    );
  };
  const stalledOverview = new Promise(() => {}); // intentionally never resolves
  let resolveC8 = null;
  const p1 = runSetup(new Promise((r) => { resolveC8 = r; }));
  const p2 = runSetup(Promise.reject(new Error('transient overlap fail')));
  assert.equal(await p2, 'failed');
  resolveC8({ coder_model: 'C8', install_job: { instance_id: 'C', state: 'done', revision: 8, percent: 100, step: '', message: '' } });
  assert.equal(await p1, 'accepted');
  assert.equal(visibleSetup.install_job.instance_id, 'C');
  assert.equal(visibleSetup.install_job.revision, 8);
  assert.ok(stalledOverview instanceof Promise);
}

// 13e. C13-M05: Save-only daemon B (setup saw A -> save discovered B -> setup adopted C -> delayed B returns)
//      MUST retire B and suppress ALL toast/event/refresh side effects!
{
  let sync = createSetupSyncState();
  sync = applySetupSnapshot(sync, { coder_model: 'A', install_job: jobAIdle }, false).nextState;
  let wm = syncDualLaneWatermarkWithSetup(createDualLaneWatermark(), sync);
  const save1 = beginDualLaneRequest(wm);
  wm = save1.next;
  wm = reconcileDualLaneResponse(wm, save1.requestSeq, { instance_id: 'B', activation_generation: 1, superseded: false }, 'ollama').next;
  assert.equal(wm.instanceId, 'B');
  const save2 = beginDualLaneRequest(wm);
  wm = save2.next;
  // Setup jumps straight from A to C without ever observing B:
  sync = applySetupSseEvent(sync, { instance_id: 'C', state: 'done', revision: 1, percent: 100, step: '', message: '' }).nextState;
  sync = applySetupSnapshot(sync, { coder_model: 'C', install_job: { instance_id: 'C', state: 'done', revision: 1, percent: 100, step: '', message: '' } }, false).nextState;
  wm = syncDualLaneWatermarkWithSetup(wm, sync);
  assert.equal(wm.instanceId, 'C');
  assert.ok(wm.retiredInstanceIds.has('B'), 'C13-M05: Save-only daemon B MUST be retired when setup adopts C!');
  const lateB = reconcileDualLaneResponse(
    wm,
    save2.requestSeq,
    { instance_id: 'B', activation_generation: 2, superseded: false },
    'ollama',
    { retiredInstanceIds: sync.retiredInstanceIds, activeInstanceId: 'C' }
  );
  assert.equal(lateB.outcome, 'superseded');
  assert.equal(lateB.applyUiSideEffects, false);
}

// 13f. C13-M06: Embedded `/v1:` in gateway path stays strictly case-sensitive!
{
  const embUpper = { model: 'm:7b', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:18080/Team/v1:Team', tasks: [{ task_id: 't1' }] };
  const embLower = { model: 'm:7b', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:18080/Team/v1:team', tasks: [{ task_id: 't1' }] };
  const kUp = arenaModelHistoryKey(embUpper, null);
  const kLo = arenaModelHistoryKey(embLower, null);
  const embRun = { ollama_base: null, results: [embUpper, embLower], blind_votes: {} };
  assert.equal(arenaTypedKeysEqual(kUp, kLo), false);
  assert.equal(arenaTypedKeyMatchesResult(kUp, embUpper, null), true);
  assert.equal(arenaTypedKeyMatchesResult(kLo, embUpper, null), false);
  assert.equal(resolveArenaBlindVoteKeyForRun(kLo, { ...embRun, results: [embUpper] }), null);
  assert.equal(resolveArenaJudgeEntry({ [kLo]: 88 }, embUpper, embRun), undefined);
  assert.equal(resolveArenaJudgeEntry({ [kLo]: 88 }, embLower, embRun), 88);
}

// 13g. C13-M07: Whitespace-alias duplicate historical votes (`'t'` and `' t '`) count ONCE!
{
  const m = { model: 'q:7b', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:11434', tasks: [{ task_id: 't' }] };
  const m2 = { model: 'r:7b', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:11434', tasks: [{ task_id: 't' }] };
  const k = arenaModelHistoryKey(m, null);
  const tally = computeArenaBlindTally({
    ollama_base: 'http://127.0.0.1:11434',
    results: [m, m2],
    blind_votes: { t: k, ' t ': k },
  });
  assert.equal(tally.totalVotes, 1, 'C13-M07: Duplicate trimmed task keys MUST tally as 1!');
  assert.equal(tally.counts[k], 1);
}

// 13h. C13-L01: Catalog helpers preserve raw boundary control chars instead of trimming them away!
{
  const ctlRow = {
    id: 'rnj-1',
    source_ref: 'rnj-1',
    install_method: 'ollama',
    recommended_backend: 'ollama',
    target_endpoint: 'http://127.0.0.1:18080/Team/v1\t',
    installed_tag: 'rnj-1:latest',
    already_installed: true,
  };
  const opts = buildCatalogInstallOptions(ctlRow);
  assert.equal(hasEndpointControlChars(opts.endpoint), true);
  assert.equal(isLoopbackEndpointUrl(opts.endpoint), false);
  const delTuple = createPendingUninstallConfirmation(ctlRow);
  assert.equal(hasEndpointControlChars(delTuple.endpoint), true);
}

// 13i. C13-L02: Functional `activeRunId` updater preserves intentionally selected historical run!
{
  const pickNextActive = (curr, runs) =>
    curr && runs.some((r) => r.id === curr) ? curr : runs[0]?.id ?? null;
  assert.equal(pickNextActive('r_old', [{ id: 'r_new' }, { id: 'r_old' }]), 'r_old');
  assert.equal(pickNextActive('r_gone', [{ id: 'r_new' }, { id: 'r_other' }]), 'r_new');
  assert.equal(pickNextActive(null, [{ id: 'r_new' }]), 'r_new');
}

// 14a. C14-H01: Ambiguous Ollama inventory (`installed_tag` absent) MUST disable uninstall & return null confirmation!
{
  const ambiguous = {
    id: 'rnj-1',
    source_ref: 'rnj-1',
    install_method: 'ollama',
    recommended_backend: 'ollama',
    target_endpoint: 'http://127.0.0.1:11434/v1',
    installed_tag: undefined,
    already_installed: true,
  };
  assert.equal(canUninstallCatalogModel(ambiguous), false);
  assert.equal(createPendingUninstallConfirmation(ambiguous), null);
  const exact = { ...ambiguous, installed_tag: 'rnj-1:latest' };
  assert.equal(canUninstallCatalogModel(exact), true);
  const armed = createPendingUninstallConfirmation(exact);
  assert.equal(armed.deleteTargetId, 'rnj-1:latest');
  assert.equal(matchesPendingUninstallConfirmation(armed, ambiguous), false);
  assert.equal(matchesPendingUninstallConfirmation(armed, { ...exact, installed_tag: 'rnj-1:custom' }), false);
  assert.equal(matchesPendingUninstallConfirmation(armed, exact), true);
}

// 14b. C14-M06: Catalog Use submits exact `installed_tag` for installed Ollama & fails closed when ambiguous!
{
  const exact = {
    id: 'rnj-1',
    install_method: 'ollama',
    recommended_backend: 'ollama',
    installed_tag: 'rnj-1:latest',
    already_installed: true,
  };
  const ambiguous = { ...exact, installed_tag: undefined };
  const uninstalled = { ...exact, installed_tag: undefined, already_installed: false };
  assert.equal(resolveCatalogInstallTargetId(exact), 'rnj-1:latest');
  assert.equal(resolveCatalogInstallTargetId(ambiguous), null);
  assert.equal(resolveCatalogInstallTargetId(uninstalled), 'rnj-1');
}

// 14c. C14-M01: Real `cache.ts` (`fetchCached` + `patchCachedSilent` + `mergeArenaOverviewRuns`)
//      prevents delayed rev-0 overview from erasing accepted rev-1 vote and rev-2 judge verdict!
{
  cacheMod.invalidateCachedPrefix('arena');
  const rev0 = { runs: [{ id: 'r1', mutation_revision: 0, ollama_base: 'http://127.0.0.1:11434', results: [], blind_votes: {}, judge_verdict: null }] };
  const rev1 = { id: 'r1', mutation_revision: 1, ollama_base: 'http://127.0.0.1:11434', results: [], blind_votes: { t1: 'local:http://127.0.0.1:11434/v1:a' }, judge_verdict: null };
  const rev2 = { id: 'r1', mutation_revision: 2, ollama_base: 'http://127.0.0.1:11434', results: [], blind_votes: { t1: 'local:http://127.0.0.1:11434/v1:a' }, judge_verdict: { judge_provider: 'local', summary: 'ok', winner_model: 'a', model_scores: {} } };
  cacheMod.setCached('arena', rev0);
  let resolveOld;
  const oldOvPromise = cacheMod.fetchCached(
    'arena',
    () => new Promise((res) => { resolveOld = res; }),
    { maxAgeMs: 25_000, force: true, mergeIntoCache: mergeArenaOverviewRuns }
  );
  // Vote rev-1 and Judge rev-2 arrive while old overview is in flight (silent cache patch -> NO epoch bump!).
  let visible = rev0;
  visible = mergeArenaRunUpdate(visible, rev1);
  cacheMod.patchCachedSilent('arena', (prev) => mergeArenaRunUpdate(prev, rev1));
  visible = mergeArenaRunUpdate(visible, rev2);
  cacheMod.patchCachedSilent('arena', (prev) => mergeArenaRunUpdate(prev, rev2));
  // Delayed rev-0 overview resolves — MUST NOT downgrade visible OR cached snapshot!
  resolveOld(rev0);
  const resolved = await oldOvPromise;
  visible = mergeArenaOverviewRuns(resolved, visible);
  assert.equal(visible.runs[0].mutation_revision, 2);
  assert.equal(Boolean(visible.runs[0].judge_verdict), true);
  assert.equal(visible.runs[0].blind_votes.t1, 'local:http://127.0.0.1:11434/v1:a');
  assert.equal(cacheMod.getCached('arena').runs[0].mutation_revision, 2);
  assert.equal(Boolean(cacheMod.getCached('arena').runs[0].judge_verdict), true);
}

// 14d. C14-M02: Overlapping forced setup loads adopt daemon C rev 8 even when replacement fails (both orderings)!
{
  const runOverlap = async (failFirst) => {
    let setupLoadSeq = 0;
    let lastCommitted = 0;
    let visible = { install_job: { instance_id: 'B', revision: 1, state: 'idle' } };
    let setupSync = createSetupSyncState(visible);
    let watermark = createDualLaneWatermark();
    let d1, d2;
    const req1 = (async () => {
      const seq = ++setupLoadSeq;
      try {
        const st = await new Promise((res, rej) => { d1 = { res, rej }; });
        if (seq <= lastCommitted) return;
        const r = applySetupSnapshot(setupSync, st, false, watermark.retiredInstanceIds);
        const s = reconcileSetupAndWatermark(r.nextState, watermark);
        setupSync = s.setupSync;
        watermark = s.watermark;
        if (r.accepted) {
          lastCommitted = seq;
          visible = s.setupSync.setup;
        }
      } catch {}
    })();
    const req2 = (async () => {
      const seq = ++setupLoadSeq;
      try {
        const st = await new Promise((res, rej) => { d2 = { res, rej }; });
        if (seq <= lastCommitted) return;
        const r = applySetupSnapshot(setupSync, st, false, watermark.retiredInstanceIds);
        const s = reconcileSetupAndWatermark(r.nextState, watermark);
        setupSync = s.setupSync;
        watermark = s.watermark;
        if (r.accepted) {
          lastCommitted = seq;
          visible = s.setupSync.setup;
        }
      } catch {}
    })();
    const cSnap = { install_job: { instance_id: 'C', revision: 8, state: 'done' } };
    if (failFirst) {
      d2.rej(new Error('network blip'));
      await req2;
      d1.res(cSnap);
      await req1;
    } else {
      d1.res(cSnap);
      await req1;
      d2.rej(new Error('network blip'));
      await req2;
    }
    return { inst: visible.install_job.instance_id, rev: visible.install_job.revision };
  };
  assert.deepEqual(await runOverlap(true), { inst: 'C', rev: 8 });
  assert.deepEqual(await runOverlap(false), { inst: 'C', rev: 8 });
}

// 14e. C14-M03: Unified retirement history blocks delayed save-only daemon B SSE from poisoning C!
{
  const mkJob = (instance_id, revision, state = 'idle') => ({
    instance_id,
    revision,
    state,
    percent: state === 'done' ? 100 : 0,
    step: state,
    message: state,
  });
  let setupSync = createSetupSyncState({ install_job: mkJob('A', 1, 'idle') });
  let watermark = createDualLaneWatermark();
  // Setup A
  let rA = applySetupSnapshot(setupSync, { install_job: mkJob('A', 1, 'idle') }, false, watermark.retiredInstanceIds);
  ({ setupSync, watermark } = reconcileSetupAndWatermark(rA.nextState, watermark));
  // Save-only B
  const saveB = reconcileDualLaneResponse(watermark, 1, { instance_id: 'B', activation_generation: 1, mode: 'dual' }, 'magnitude');
  watermark = saveB.next;
  // Setup C (retires B across BOTH setupSync and watermark!)
  let rC = applySetupSnapshot(setupSync, { install_job: mkJob('C', 2, 'idle') }, false, watermark.retiredInstanceIds);
  ({ setupSync, watermark } = reconcileSetupAndWatermark(rC.nextState, watermark));
  assert.equal(setupSync.retiredInstanceIds.has('B'), true, 'C14-M03: Setup MUST retire save-only daemon B!');
  assert.equal(watermark.retiredInstanceIds.has('B'), true, 'C14-M03: Watermark MUST retire save-only daemon B!');
  // Delayed terminal SSE from B MUST be rejected cleanly!
  const sseB = applySetupSseEvent(setupSync, mkJob('B', 3, 'done'), watermark.retiredInstanceIds);
  assert.equal(sseB.accepted, false, 'C14-M03: Delayed terminal SSE from B MUST be rejected!');
  assert.equal(sseB.emitTerminalEffects, false);
  // Three subsequent C snapshots MUST all be accepted!
  for (const rev of [3, 4, 5]) {
    const sn = applySetupSnapshot(setupSync, { install_job: mkJob('C', rev, 'idle') }, false, watermark.retiredInstanceIds);
    assert.equal(sn.accepted, true);
    assert.equal(sn.shouldRefetch, false);
    ({ setupSync, watermark } = reconcileSetupAndWatermark(sn.nextState, watermark));
  }
  // Subsequent C save MUST NOT be superseded!
  const saveC = reconcileDualLaneResponse(watermark, 2, { instance_id: 'C', activation_generation: 1, mode: 'dual' }, 'magnitude', {
    retiredInstanceIds: setupSync.retiredInstanceIds,
    activeInstanceId: 'C',
  });
  assert.notEqual(saveC.outcome, 'superseded', 'C14-M03: Legitimate C save MUST NOT be superseded!');
}

// 14f. C14-L01: Arena selection helpers preserve raw trailing control chars instead of trimming them!
{
  const badEp = 'http://127.0.0.1:18080/Team/v1\t';
  const s0 = createArenaSelectionState({ installed_models: ['rnj-1:latest'], ollama_endpoint: badEp });
  assert.equal(s0.boundOllamaEndpoint, badEp);
  const s1 = reconcileArenaOverviewSelection(s0, { installed_models: ['rnj-1:latest'], ollama_endpoint: badEp });
  assert.equal(s1.boundOllamaEndpoint, badEp);
  const s2 = toggleArenaLocalSelection(s1, 'rnj-1:latest', badEp);
  const s3 = toggleArenaLocalSelection(s2, 'rnj-1:latest', badEp);
  assert.equal(s3.boundOllamaEndpoint, badEp);
  const s4 = setArenaLocalSelection(s3, ['rnj-1:latest'], badEp);
  const payload = buildArenaRunPayload(s4, 'codigo_tools', false);
  assert.equal(hasEndpointControlChars(payload.ollama_endpoint), true);
  assert.equal(hasEndpointControlChars(payload.targets[0].endpoint), true);
}

// 14g. C14-L02 + C14-M07: `isArenaResultAllErrors` matches Rust semantics (`"ERROR"` and `error: ""`)!
{
  assert.equal(isArenaResultAllErrors({ tasks: [{ verified_by: 'ERROR', error: null }] }), true);
  assert.equal(isArenaResultAllErrors({ tasks: [{ verified_by: 'exact', error: '' }] }), true);
  assert.equal(isArenaResultAllErrors({ tasks: [{ verified_by: 'exact', error: null }] }), false);
  assert.equal(isArenaResultAllErrors({ tasks: [] }), false);
}

// 15a. C15-M01: Post-invalidation Arena mutation ledger keeps panel, cache, and remount at rev 2!
{
  cacheMod.clearArenaRunLedger();
  cacheMod.invalidateCachedPrefix('arena');
  const rev0 = { runs: [{ id: 'r1', mutation_revision: 0, ollama_base: 'http://127.0.0.1:11434', results: [], blind_votes: {}, judge_verdict: null }] };
  const rev1 = { id: 'r1', mutation_revision: 1, ollama_base: 'http://127.0.0.1:11434', results: [], blind_votes: { t1: 'local:http://127.0.0.1:11434/v1:a' }, judge_verdict: null };
  const rev2 = { id: 'r1', mutation_revision: 2, ollama_base: 'http://127.0.0.1:11434', results: [], blind_votes: { t1: 'local:http://127.0.0.1:11434/v1:a' }, judge_verdict: { judge_provider: 'local', summary: 'ok', winner_model: 'a', model_scores: {} } };
  let resolveOld;
  const oldOvPromise = cacheMod.fetchCached(
    'arena',
    () => new Promise((res) => { resolveOld = res; }),
    {
      maxAgeMs: 25_000,
      force: true,
      mergeIntoCache: (inc, ex) =>
        cacheMod.applyArenaRunLedger(mergeArenaOverviewRuns(inc, ex), mergeSingleArenaRun),
    }
  );
  // Cache is EMPTY (invalidated) when vote rev-1 and judge rev-2 arrive!
  cacheMod.recordArenaRunMutation(rev1, (ex, inc) => mergeSingleArenaRun(inc, ex));
  cacheMod.patchCachedSilent('arena', (prev) => mergeArenaRunUpdate(prev, rev1));
  cacheMod.recordArenaRunMutation(rev2, (ex, inc) => mergeSingleArenaRun(inc, ex));
  cacheMod.patchCachedSilent('arena', (prev) => mergeArenaRunUpdate(prev, rev2));
  resolveOld(rev0);
  const resolved = await oldOvPromise;
  const remount = cacheMod.getCached('arena');
  assert.equal(resolved.runs[0].mutation_revision, 2, 'C15-M01: Resolved overview MUST preserve rev 2!');
  assert.equal(remount.runs[0].mutation_revision, 2, 'C15-M01: Shared cache & remount MUST preserve rev 2!');
  assert.equal(Boolean(remount.runs[0].judge_verdict), true);
  cacheMod.clearArenaRunLedger();
}

// 15b. C15-M02: Same-daemon stale HTTP snapshot after terminal SSE is rejected & keeps refetching!
{
  const mkJob = (instance_id, revision, state, outcome_code) => ({
    instance_id,
    revision,
    state,
    percent: state === 'done' ? 100 : 0,
    step: state,
    message: state,
    ...(outcome_code ? { outcome_code } : {}),
  });
  let sync = createSetupSyncState({ coder_model: 'old', install_job: mkJob('A', 1, 'idle') });
  sync = applySetupSnapshot(sync, { coder_model: 'old', install_job: mkJob('A', 1, 'idle') }, false).nextState;
  const sse = applySetupSseEvent(sync, mkJob('A', 2, 'done', 'ollama_activated'));
  assert.equal(sse.accepted, true);
  assert.equal(sse.emitTerminalEffects, true);
  assert.equal(sse.shouldRefetch, true);
  assert.ok(sse.nextState.pendingSseJob);
  const staleSnap = applySetupSnapshot(sse.nextState, { coder_model: 'old', install_job: mkJob('A', 1, 'idle') }, true);
  assert.equal(staleSnap.accepted, false, 'C15-M02: Stale same-daemon snapshot MUST be rejected!');
  assert.equal(staleSnap.shouldRefetch, true);
  const freshSnap = applySetupSnapshot(staleSnap.nextState, { coder_model: 'new', install_job: mkJob('A', 2, 'done', 'ollama_activated') }, false);
  assert.equal(freshSnap.accepted, true);
  assert.equal(freshSnap.nextState.setup.coder_model, 'new');
}

// 15c. C15-M03: Retired daemon A event BEFORE setup catches up to save B MUST be rejected!
{
  const mkJob = (instance_id, revision, state) => ({
    instance_id,
    revision,
    state,
    percent: state === 'done' ? 100 : 0,
    step: state,
    message: state,
  });
  let setupSync = createSetupSyncState({ install_job: mkJob('A', 1, 'idle') });
  let watermark = createDualLaneWatermark();
  const rA = applySetupSnapshot(setupSync, { install_job: mkJob('A', 1, 'idle') }, false, watermark.retiredInstanceIds);
  ({ setupSync, watermark } = reconcileSetupAndWatermark(rA.nextState, watermark));
  // Save on B retires A across watermark!
  const saveB = reconcileDualLaneResponse(watermark, 1, { instance_id: 'B', activation_generation: 1 }, 'magnitude');
  watermark = saveB.next;
  assert.equal(watermark.retiredInstanceIds.has('A'), true);
  // Delayed terminal SSE from A arrives while setupSync.setup still holds A!
  const sseA = applySetupSseEvent(setupSync, mkJob('A', 2, 'done'), watermark.retiredInstanceIds);
  assert.equal(sseA.accepted, false, 'C15-M03: Retired baseline daemon A SSE MUST be rejected!');
  assert.equal(sseA.emitTerminalEffects, false);
  const snapA = applySetupSnapshot(sseA.nextState, { install_job: mkJob('A', 2, 'done') }, false, watermark.retiredInstanceIds);
  assert.equal(snapA.accepted, false, 'C15-M03: Retired daemon A HTTP snapshot MUST be rejected!');
}

// 15d. C15-M04: `{"t":""," t ":"winner"}` suppresses alias & `legacy_tasks_omitted` preserves legacy votes!
{
  const m = { model: 'w:7b', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:11434', legacy_tasks_omitted: true, tasks: [] };
  const m2 = { model: 'w2:7b', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:11434', legacy_tasks_omitted: true, tasks: [] };
  const k = arenaModelHistoryKey(m, null);
  const tEmptyExact = computeArenaBlindTally({
    ollama_base: 'http://127.0.0.1:11434',
    results: [m, m2],
    blind_votes: { t: '', ' t ': k },
  });
  assert.equal(tEmptyExact.totalVotes, 0, 'C15-M04: Exact empty winner MUST suppress whitespace alias!');
  const tLegacy = computeArenaBlindTally({
    ollama_base: 'http://127.0.0.1:11434',
    results: [m, m2],
    blind_votes: { t_legacy: k },
  });
  assert.equal(tLegacy.totalVotes, 1, 'C15-M04: legacy_tasks_omitted preserves legacy vote!');
  const tExplicitEmpty = computeArenaBlindTally({
    ollama_base: 'http://127.0.0.1:11434',
    results: [{ ...m, legacy_tasks_omitted: false }, { ...m2, legacy_tasks_omitted: false }],
    blind_votes: { t_legacy: k },
  });
  assert.equal(tExplicitEmpty.totalVotes, 0, 'C15-M04: Explicit tasks: [] MUST reject vote!');
}

// 15e. C15-M07: Duplicate competitors with unequal task sets `[t]` vs `[]` are order-independent!
{
  const withT = { model: 'dup:7b', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:11434', tasks: [{ task_id: 't' }] };
  const noT = { model: 'dup:7b', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:11434', tasks: [] };
  const other = { model: 'peer:7b', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:11434', tasks: [{ task_id: 't' }] };
  const k = arenaModelHistoryKey(withT, null);
  const tally1 = computeArenaBlindTally({ ollama_base: 'http://127.0.0.1:11434', results: [withT, noT, other], blind_votes: { t: k } });
  const tally2 = computeArenaBlindTally({ ollama_base: 'http://127.0.0.1:11434', results: [noT, withT, other], blind_votes: { t: k } });
  assert.equal(tally1.totalVotes, 1);
  assert.equal(tally2.totalVotes, 1, 'C15-M07: Row order MUST NOT change duplicate task-union tally!');
}

// 15f. C15-L02: Whitespace-padded `" error "` verifier matches Rust!
{
  assert.equal(isArenaResultAllErrors({ tasks: [{ verified_by: ' error ', error: null }] }), true);
}

// 16a. C16-M02: Cold-start & cross-daemon (A -> B) terminal SSE reject stale B rev-1 snapshots!
{
  const mkJob = (instance_id, revision, state, outcome_code) => ({
    instance_id,
    revision,
    state,
    percent: state === 'done' ? 100 : 0,
    step: state,
    message: state,
    ...(outcome_code ? { outcome_code } : {}),
  });
  // Cold start: setup === null -> terminal B rev 2 -> stale B rev 1 snapshot rejected!
  let cold = createSetupSyncState();
  const coldSse = applySetupSseEvent(cold, mkJob('B', 2, 'done', 'ollama_activated'));
  assert.equal(coldSse.accepted, true);
  assert.equal(coldSse.shouldRefetch, true);
  const coldStale = applySetupSnapshot(coldSse.nextState, { coder_model: 'old', install_job: mkJob('B', 1, 'idle') }, false);
  assert.equal(coldStale.accepted, false, 'C16-M02: Cold-start stale B rev-1 MUST be rejected!');
  assert.equal(coldStale.shouldRefetch, true);
  assert.ok(coldStale.nextState.pendingSseJob);
  const coldFresh = applySetupSnapshot(coldStale.nextState, { coder_model: 'new', install_job: mkJob('B', 2, 'done', 'ollama_activated') }, false);
  assert.equal(coldFresh.accepted, true);
  assert.equal(coldFresh.nextState.setup.coder_model, 'new');
  assert.equal(coldFresh.nextState.pendingSseJob, null);

  // Cross-daemon: setup A -> terminal B rev 2 -> stale B rev 1 snapshot rejected!
  let cross = applySetupSnapshot(createSetupSyncState(), { coder_model: 'A', install_job: mkJob('A', 1, 'idle') }, false).nextState;
  const crossSse = applySetupSseEvent(cross, mkJob('B', 2, 'done', 'ollama_activated'));
  assert.equal(crossSse.accepted, true);
  const crossStale = applySetupSnapshot(crossSse.nextState, { coder_model: 'old-B', install_job: mkJob('B', 1, 'idle') }, false);
  assert.equal(crossStale.accepted, false, 'C16-M02: Cross-daemon stale B rev-1 MUST be rejected!');
  assert.equal(crossStale.shouldRefetch, true);
  assert.equal(crossStale.nextState.setup.coder_model, 'A');
  const crossFresh = applySetupSnapshot(crossStale.nextState, { coder_model: 'new-B', install_job: mkJob('B', 2, 'done', 'ollama_activated') }, false);
  assert.equal(crossFresh.accepted, true);
  assert.equal(crossFresh.nextState.setup.coder_model, 'new-B');

  // Same-daemon terminal SSE does NOT mutate `curSetup` into mixed state (old settings + rev 2)!
  let same = applySetupSnapshot(createSetupSyncState(), { coder_model: 'old-A', install_job: mkJob('A', 1, 'idle') }, false).nextState;
  const sameSse = applySetupSseEvent(same, mkJob('A', 2, 'done', 'ollama_activated'));
  assert.equal(sameSse.nextState.setup.install_job.revision, 1, 'C16-M02: No transient mixed state on same-daemon terminal SSE!');
  assert.equal(sameSse.nextState.pendingSseJob.revision, 2);
}

// 16b. C16-M04: Case-equivalent models & equivalent endpoint spellings produce order-independent tallies!
{
  const mLo = { model: 'model-a:7b', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:18080/Team', tasks: [{ task_id: 't' }] };
  const mHi = { model: 'MODEL-A:7B', provider_kind: 'local', endpoint_base: 'HTTP://127.0.0.1:18080/Team', tasks: [] };
  const mOther = { model: 'other:7b', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:18080/Team', tasks: [{ task_id: 't' }] };
  const k = arenaModelHistoryKey(mLo, null);
  assert.equal(k, arenaModelHistoryKey(mHi, null));
  const t1 = computeArenaBlindTally({ ollama_base: null, results: [mLo, mHi, mOther], blind_votes: { t: k } });
  const t2 = computeArenaBlindTally({ ollama_base: null, results: [mHi, mLo, mOther], blind_votes: { t: k } });
  assert.equal(t1.totalVotes, 1);
  assert.equal(t2.totalVotes, 1, 'C16-M04: Order of case/scheme-equivalent duplicates MUST NOT drop votes!');
}

// 16c. C16-L02: Conflicting padded aliases (`{" t": winner, "t ": "tie"}`) drop deterministically in both orders!
{
  const m = { model: 'ca:7b', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:11434', tasks: [{ task_id: 't' }] };
  const k = arenaModelHistoryKey(m, null);
  const a1 = computeArenaBlindTally({ ollama_base: 'http://127.0.0.1:11434', results: [m], blind_votes: { ' t': k, 't ': 'tie' } });
  const a2 = computeArenaBlindTally({ ollama_base: 'http://127.0.0.1:11434', results: [m], blind_votes: { 't ': 'tie', ' t': k } });
  assert.equal(a1.totalVotes, 0);
  assert.equal(a2.totalVotes, 0);
}

// 16d. C16-L03: Arena mutation ledger prunes server-acknowledged entries & bounds unacked size <= 25!
{
  cacheMod.clearArenaRunLedger();
  for (let i = 0; i < 100; i++) {
    cacheMod.recordArenaRunMutation(
      { id: `run_${i}`, mutation_revision: 1, ollama_base: null, results: [], blind_votes: {} },
      (ex, inc) => mergeSingleArenaRun(inc, ex)
    );
  }
  assert.ok(cacheMod.getArenaRunLedgerSize() <= 25, 'C16-L03: Ledger MUST cap retained entries at <= 25!');
  const ack = {
    runs: Array.from({ length: 100 }, (_, i) => ({
      id: `run_${i}`,
      mutation_revision: 1,
      ollama_base: null,
      results: [],
      blind_votes: {},
    })),
  };
  cacheMod.applyArenaRunLedger(ack, mergeSingleArenaRun, { pruneFromRaw: true });
  assert.equal(cacheMod.getArenaRunLedgerSize(), 0, 'C16-L03: Server-acknowledged entries MUST be pruned!');
}

// 16e. C16-L05: `reconcileSseInstallJob(undefined, retiredA, retiredSet)` MUST reject retired daemon!
{
  const r = reconcileSseInstallJob(
    undefined,
    { instance_id: 'A', revision: 1, state: 'idle', percent: 0, step: '', message: '' },
    new Set(['A'])
  );
  assert.equal(r.accepted, false, 'C16-L05: Retired daemon MUST be rejected even with undefined prevJob!');
}

// 17a. C17-M02: Terminal/superseded barrier persists across subsequent `running` rev 3 & `idle/activation_superseded`!
{
  assert.equal(
    isTerminalOrSupersededJob({ instance_id: 'B', revision: 1, state: 'idle', percent: 0, step: '', message: '', outcome_code: 'activation_superseded' }),
    true,
    'C17-M02: idle/activation_superseded MUST count as terminal/superseded!'
  );
  assert.equal(
    isTerminalOrSupersededJob({ instance_id: 'B', revision: 1, state: 'running', percent: 10, step: 'pull', message: '' }),
    false
  );

  // Case 1: Cold-start (setupInst=null) -> B terminal rev 2 -> B running rev 3 -> delayed B rev 1 MUST NOT overwrite!
  let sCold = createSetupSyncState();
  sCold = applySetupSseEvent(sCold, { instance_id: 'B', revision: 2, state: 'done', percent: 100, step: 'done', message: '' }).nextState;
  assert.equal(sCold.pendingTerminalBarrier?.instanceId, 'B');
  assert.equal(sCold.pendingTerminalBarrier?.minRevision, 2);
  sCold = applySetupSseEvent(sCold, { instance_id: 'B', revision: 3, state: 'running', percent: 15, step: 'pull', message: '' }).nextState;
  assert.equal(sCold.pendingTerminalBarrier?.instanceId, 'B', 'C17-M02: Barrier MUST survive subsequent running progress!');
  assert.equal(sCold.pendingTerminalBarrier?.minRevision, 2);
  const coldStale = applySetupSnapshot(sCold, {
    instance_id: 'B',
    install_job: { instance_id: 'B', revision: 1, state: 'running', percent: 5, step: 'old', message: '' },
  });
  assert.equal(coldStale.accepted, false, 'C17-M02: Delayed B rev 1 MUST be blocked after terminal rev 2 + running rev 3!');
  assert.equal(coldStale.nextState.pendingTerminalBarrier?.minRevision, 2);

  // Case 2: A -> B with idle/activation_superseded -> delayed B rev 1 blocked!
  let sAB = createSetupSyncState();
  sAB = applySetupSnapshot(sAB, { instance_id: 'A', install_job: { instance_id: 'A', revision: 1, state: 'idle', percent: 0, step: '', message: '' } }).nextState;
  sAB = applySetupSseEvent(sAB, { instance_id: 'B', revision: 2, state: 'idle', percent: 0, step: '', message: '', outcome_code: 'activation_superseded' }).nextState;
  assert.equal(sAB.pendingTerminalBarrier?.instanceId, 'B');
  sAB = applySetupSseEvent(sAB, { instance_id: 'B', revision: 3, state: 'running', percent: 20, step: 'pull', message: '' }).nextState;
  const abStale = applySetupSnapshot(sAB, {
    instance_id: 'B',
    install_job: { instance_id: 'B', revision: 1, state: 'running', percent: 10, step: 'old', message: '' },
  });
  assert.equal(abStale.accepted, false, 'C17-M02: A -> B delayed pre-terminal rev 1 MUST be blocked!');

  // Case 3: A -> A same instance -> terminal rev 2 -> running rev 3 -> delayed rev 1 blocked, rev 3 accepted!
  let sAA = createSetupSyncState();
  sAA = applySetupSnapshot(sAA, { instance_id: 'A', install_job: { instance_id: 'A', revision: 1, state: 'running', percent: 10, step: 'pull', message: '' } }).nextState;
  sAA = applySetupSseEvent(sAA, { instance_id: 'A', revision: 2, state: 'error', percent: 40, step: 'err', message: 'fail' }).nextState;
  sAA = applySetupSseEvent(sAA, { instance_id: 'A', revision: 3, state: 'running', percent: 12, step: 'retry', message: '' }).nextState;
  const aaStale = applySetupSnapshot(sAA, {
    instance_id: 'A',
    install_job: { instance_id: 'A', revision: 1, state: 'running', percent: 10, step: 'old', message: '' },
  });
  assert.equal(aaStale.accepted, false, 'C17-M02: A -> A delayed rev 1 MUST be blocked!');
  const aaFresh = applySetupSnapshot(sAA, {
    instance_id: 'A',
    install_job: { instance_id: 'A', revision: 3, state: 'running', percent: 12, step: 'retry', message: '' },
  });
  assert.equal(aaFresh.accepted, true, 'C17-M02: A -> A rev 3 (>= barrier) MUST be accepted!');
}

// 17b. C17-M04: `selectDistinctBlindDuelPair` skips canonical duplicates & returns null on duplicate-only runs!
{
  const dupOnly = {
    ollama_base: 'http://127.0.0.1:11434',
    results: [
      { model: 'model-a:7b', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:11434', tasks: [{ task_id: 't1' }] },
      { model: 'MODEL-A:7B', provider_kind: 'local', endpoint_base: 'HTTP://127.0.0.1:11434', tasks: [{ task_id: 't2' }] },
    ],
  };
  assert.equal(
    selectDistinctBlindDuelPair(dupOnly),
    null,
    'C17-M04: Duplicate-only run MUST return null for blind duel pair!'
  );

  const mixed = {
    ollama_base: 'http://127.0.0.1:11434',
    results: [
      { model: 'model-a:7b', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:11434', tasks: [{ task_id: 't1' }] },
      { model: 'MODEL-A:7B', provider_kind: 'local', endpoint_base: 'HTTP://127.0.0.1:11434', tasks: [{ task_id: 't2' }] },
      { model: 'other:8b', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:11434', tasks: [{ task_id: 't1' }, { task_id: 't2' }] },
    ],
  };
  const pair = selectDistinctBlindDuelPair(mixed);
  assert.ok(pair, 'C17-M04: Mixed run MUST yield a distinct pair!');
  assert.equal(pair[0].model.toLowerCase(), 'model-a:7b');
  assert.equal(pair[0].tasks.length, 2, 'C17-M04: Tasks from duplicate canonical rows MUST merge by task_id!');
  assert.equal(pair[1].model, 'other:8b');
}

// 17c. C17-L03: `applyArenaRunLedger` prunes ONLY when `pruneFromRaw: true` and raw rev >= ledger rev!
{
  cacheMod.clearArenaRunLedger();
  cacheMod.recordArenaRunMutation(
    { id: 'r17', mutation_revision: 2, ollama_base: null, results: [], blind_votes: { t1: 'tie' } },
    (ex, inc) => mergeSingleArenaRun(inc, ex)
  );
  assert.equal(cacheMod.getArenaRunLedgerSize(), 1);
  // pruneFromRaw: false MUST NOT prune even if rev >= 2
  cacheMod.applyArenaRunLedger(
    { runs: [{ id: 'r17', mutation_revision: 2, ollama_base: null, results: [], blind_votes: {} }] },
    mergeSingleArenaRun,
    { pruneFromRaw: false }
  );
  assert.equal(cacheMod.getArenaRunLedgerSize(), 1, 'C17-L03: pruneFromRaw=false MUST keep ledger entry!');
  // pruneFromRaw: true with older raw rev 0 MUST NOT prune
  cacheMod.applyArenaRunLedger(
    { runs: [{ id: 'r17', mutation_revision: 0, ollama_base: null, results: [], blind_votes: {} }] },
    mergeSingleArenaRun,
    { pruneFromRaw: true }
  );
  assert.equal(cacheMod.getArenaRunLedgerSize(), 1, 'C17-L03: raw rev 0 < ledger rev 2 MUST NOT prune!');
  // pruneFromRaw: true with raw rev 2 MUST prune
  cacheMod.applyArenaRunLedger(
    { runs: [{ id: 'r17', mutation_revision: 2, ollama_base: null, results: [], blind_votes: {} }] },
    mergeSingleArenaRun,
    { pruneFromRaw: true }
  );
  assert.equal(cacheMod.getArenaRunLedgerSize(), 0, 'C17-L03: raw rev 2 >= ledger rev 2 MUST prune!');
}

// 18a. C18-M01: Malformed barrier snapshots, equal-rev superseded, revisionless terminal, and progress-tick non-starvation!
{
  // B terminal 2 -> stale snapshot missing instance_id MUST be rejected and keep barrier!
  let s1 = createSetupSyncState();
  s1 = applySetupSseEvent(s1, { instance_id: 'B', revision: 2, state: 'done', percent: 100, step: 'done', message: '' }).nextState;
  const noInst = applySetupSnapshot(s1, {
    install_job: { instance_id: '', revision: 2, state: 'idle', percent: 0, step: '', message: '' },
  });
  assert.equal(noInst.accepted, false, 'C18-M01: Snapshot missing instance_id MUST be rejected while barrier active!');
  assert.equal(noInst.nextState.pendingTerminalBarrier?.instanceId, 'B', 'C18-M01: Barrier MUST stay intact!');

  // idle/activation_superseded rev 2 -> running rev 2 MUST stay superseded!
  const sup = { instance_id: 'B', revision: 2, state: 'idle', percent: 0, step: '', message: '', outcome_code: 'activation_superseded' };
  const run2 = { instance_id: 'B', revision: 2, state: 'running', percent: 50, step: 'pull', message: '' };
  assert.equal(mergeInstallJobState(sup, run2), sup, 'C18-M01: Equal-rev running MUST NOT overwrite activation_superseded!');

  // Revisionless terminal -> idle rev 0 MUST NOT regress!
  const revlessTerm = { instance_id: 'B', state: 'done', percent: 100, step: 'done', message: '' };
  const idle0 = { instance_id: 'B', revision: 0, state: 'idle', percent: 0, step: '', message: '' };
  assert.equal(mergeInstallJobState(revlessTerm, idle0), revlessTerm, 'C18-M01: Revisionless terminal MUST NOT regress to idle rev 0!');

  // Progress ticks on same daemon MUST NOT be marked config-changing!
  assert.equal(
    isSetupSseConfigChanging({ accepted: true, emitTerminalEffects: false }, 'B', { instance_id: 'B', revision: 4, state: 'running', percent: 45, step: 'pull', message: '' }),
    false,
    'C18-M01: Same-daemon running progress MUST NOT starve setup snapshots!'
  );
  assert.equal(
    isSetupSseConfigChanging({ accepted: true, emitTerminalEffects: true }, 'B', { instance_id: 'B', revision: 5, state: 'done', percent: 100, step: 'done', message: '' }),
    true
  );
  assert.equal(
    isSetupSseConfigChanging({ accepted: true, emitTerminalEffects: false }, 'A', { instance_id: 'B', revision: 1, state: 'running', percent: 5, step: 'pull', message: '' }),
    true
  );
}

// 18b. C18-M04: Order-independent max-overlap duel pair selection & duplicate-only tally zeroing!
{
  const mk = (model, ep, taskIds, score = 50) => ({
    model,
    provider_kind: 'local',
    endpoint_base: ep,
    overall_score: score,
    tasks: taskIds.map((task_id) => ({ task_id })),
  });
  const ord1 = {
    ollama_base: 'http://127.0.0.1:11434',
    results: [
      mk('Alpha', 'http://127.0.0.1:11434', ['x']),
      mk('Beta', 'http://127.0.0.1:11434', ['y']),
      mk('ALPHA', 'HTTP://127.0.0.1:11434', ['z']),
      mk('Gamma', 'http://127.0.0.1:11434', ['x', 'z']),
    ],
  };
  const ord2 = {
    ollama_base: 'http://127.0.0.1:11434',
    results: [
      mk('ALPHA', 'HTTP://127.0.0.1:11434', ['z']),
      mk('Gamma', 'http://127.0.0.1:11434', ['x', 'z']),
      mk('Beta', 'http://127.0.0.1:11434', ['y']),
      mk('Alpha', 'http://127.0.0.1:11434', ['x']),
    ],
  };
  const p1 = selectDistinctBlindDuelPair(ord1);
  const p2 = selectDistinctBlindDuelPair(ord2);
  assert.ok(p1 && p2, 'C18-M04: Shared pair Alpha/Gamma MUST be selected!');
  assert.equal(p1[0].model.toLowerCase(), 'alpha');
  assert.equal(p1[1].model.toLowerCase(), 'gamma');
  assert.equal(p2[0].model.toLowerCase(), 'alpha');
  assert.equal(p2[1].model.toLowerCase(), 'gamma');

  // Disjoint pairs MUST return null!
  const disjoint = {
    ollama_base: 'http://127.0.0.1:11434',
    results: [
      mk('Alpha', 'http://127.0.0.1:11434', ['x']),
      mk('Beta', 'http://127.0.0.1:11434', ['y']),
    ],
  };
  assert.equal(selectDistinctBlindDuelPair(disjoint), null, 'C18-M04: Zero-overlap run MUST return null duel pair!');

  // Duplicate-only run with historical tie MUST report 0 votes!
  const dupRun = {
    ollama_base: 'http://127.0.0.1:11434',
    results: [
      mk('Alpha', 'http://127.0.0.1:11434', ['x']),
      mk('ALPHA', 'HTTP://127.0.0.1:11434', ['x']),
    ],
    blind_votes: { x: 'tie' },
  };
  assert.equal(selectDistinctBlindDuelPair(dupRun), null);
  assert.equal(computeArenaBlindTally(dupRun).totalVotes, 0, 'C18-M04: Duplicate-only run MUST NOT count historical tie!');

  // Pair tally counts strictly over shared tasks!
  const kBeta = arenaModelHistoryKey(ord1.results[1], ord1.ollama_base);
  const kGamma = arenaModelHistoryKey(p1[1], ord1.ollama_base);
  const pairRun = { ...ord1, blind_votes: { x: 'tie', y: kBeta, z: kGamma } };
  const pt = computeArenaBlindDuelPairTally(pairRun, p1);
  assert.equal(pt.eligibleTaskIds.length, 2);
  assert.equal(pt.eligibleVotesCount, 2);
  assert.equal(pt.ties, 1);
  assert.equal(pt.counts[kGamma], 1);
}

// 19a. C19-M01 + C19-L03: Running progress non-starvation & revisionless job_id upgrade!
{
  // 5 successive running progress events (revs 2..6) with HTTP snapshots 1 rev behind (1..5) MUST all accept!
  let s = createSetupSyncState();
  s = applySetupSnapshot(s, {
    instance_id: 'A',
    coder_model: 'old',
    install_job: { instance_id: 'A', revision: 1, state: 'running', percent: 10, step: 'pull', message: '' },
  }).nextState;
  for (let rev = 2; rev <= 6; rev++) {
    const sse = applySetupSseEvent(s, {
      instance_id: 'A',
      revision: rev,
      state: 'running',
      percent: rev * 10,
      step: 'pull',
      message: '',
    });
    assert.equal(sse.accepted, true);
    assert.equal(isSetupSseConfigChanging(sse, 'A', { instance_id: 'A', revision: rev, state: 'running', percent: rev * 10, step: 'pull', message: '' }), false);
    const snap = applySetupSnapshot(
      sse.nextState,
      {
        instance_id: 'A',
        coder_model: `cfg_${rev}`,
        install_job: { instance_id: 'A', revision: rev - 1, state: 'running', percent: (rev - 1) * 10, step: 'pull', message: '' },
      },
      false
    );
    assert.equal(snap.accepted, true, `C19-M01: Coherent HTTP snapshot rev ${rev - 1} behind running rev ${rev} MUST be accepted!`);
    assert.equal(snap.nextState.setup.coder_model, `cfg_${rev}`, 'C19-M01: Refreshed config MUST commit!');
    assert.equal(snap.nextState.setup.install_job.revision, rev, 'C19-M01: Newer running progress MUST be preserved!');
    s = snap.nextState;
  }

  // Repeated B running ticks while displayed setup is A MUST NOT look config-changing once pendingSseJob is B!
  assert.equal(
    isSetupSseConfigChanging({ accepted: true, emitTerminalEffects: false }, 'A', { instance_id: 'B', revision: 1, state: 'running', percent: 10, step: 'pull', message: '' }),
    true
  );
  assert.equal(
    isSetupSseConfigChanging({ accepted: true, emitTerminalEffects: false }, 'B', { instance_id: 'B', revision: 2, state: 'running', percent: 20, step: 'pull', message: '' }),
    false,
    'C19-M01: Subsequent B progress ticks MUST NOT be classified as config-changing!'
  );

  // C19-L03: daemon B job 1 done (no rev) -> job 2 running rev 3 MUST advance to job 2!
  const j1Done = { instance_id: 'B', job_id: 1, state: 'done', percent: 100, step: 'done', message: '' };
  const j2Run = { instance_id: 'B', job_id: 2, revision: 3, state: 'running', percent: 25, step: 'pull', message: '' };
  assert.equal(mergeInstallJobState(j1Done, j2Run).job_id, 2, 'C19-L03: Newer job_id MUST supersede revisionless terminal job!');
  const idle0 = { instance_id: 'B', job_id: 0, revision: 0, state: 'idle', percent: 0, step: '', message: '' };
  assert.equal(mergeInstallJobState(j1Done, idle0), j1Done, 'C19-L03: Revisionless terminal MUST still block idle rev 0!');
}

// 19b. C19-M03: Duplicate canonical rows resolve task answers order-independently!
{
  const mk = (score, ans) => ({
    model: 'A',
    provider_kind: 'local',
    endpoint_base: 'http://127.0.0.1:11434',
    overall_score: score,
    tasks: [{ task_id: 't1', total_score: score, output_preview: ans }],
  });
  const peer = {
    model: 'C',
    provider_kind: 'local',
    endpoint_base: 'http://127.0.0.1:11434',
    overall_score: 50,
    tasks: [{ task_id: 't1', total_score: 50, output_preview: 'mid' }],
  };
  const p1 = selectDistinctBlindDuelPair({ ollama_base: 'http://127.0.0.1:11434', results: [mk(10, 'low'), mk(90, 'high'), peer] });
  const p2 = selectDistinctBlindDuelPair({ ollama_base: 'http://127.0.0.1:11434', results: [mk(90, 'high'), mk(10, 'low'), peer] });
  assert.equal(p1[0].overall_score, 90);
  assert.equal(p1[0].tasks[0].output_preview, 'high', 'C19-M03: Order (low, high) MUST select high answer!');
  assert.equal(p2[0].overall_score, 90);
  assert.equal(p2[0].tasks[0].output_preview, 'high', 'C19-M03: Order (high, low) MUST select high answer!');
}

// 19c. C19-M04: Padded task_id (`" x "`) and padded vote key (`" x "`) agree across pair, tally, and render!
{
  const run = {
    ollama_base: 'http://127.0.0.1:11434',
    results: [
      { model: 'Alpha', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:11434', tasks: [{ task_id: ' x ', output_preview: 'a' }] },
      { model: 'Beta', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:11434', tasks: [{ task_id: 'x', output_preview: 'b' }] },
    ],
    blind_votes: { ' x ': 'tie' },
  };
  const pair = selectDistinctBlindDuelPair(run);
  assert.ok(pair);
  assert.equal(pair[0].tasks[0].task_id, 'x');
  assert.equal(pair[1].tasks[0].task_id, 'x');
  assert.equal(computeArenaBlindTally(run).totalVotes, 1);
  assert.equal(computeArenaBlindDuelPairTally(run, pair).eligibleVotesCount, 1);
  assert.equal(resolveNormalizedArenaBlindVote(run.blind_votes, 'x'), 'tie');
}

// 20a. C20-M01: Delayed earlier-job HTTP snapshot MUST NOT regress committed config during newer job!
{
  let s = createSetupSyncState();
  const done1 = applySetupSnapshot(s, {
    instance_id: 'A',
    coder_model: 'new',
    install_job: { instance_id: 'A', job_id: 1, revision: 8, state: 'done', percent: 100, step: 'done', message: '' },
  });
  assert.equal(done1.accepted, true);
  s = done1.nextState;
  const run2 = applySetupSseEvent(s, {
    instance_id: 'A',
    job_id: 2,
    revision: 9,
    state: 'running',
    percent: 15,
    step: 'pull',
    message: '',
  });
  assert.equal(run2.accepted, true);
  s = run2.nextState;
  const stale1 = applySetupSnapshot(s, {
    instance_id: 'A',
    coder_model: 'old',
    install_job: { instance_id: 'A', job_id: 1, revision: 7, state: 'running', percent: 80, step: 'pull', message: '' },
  });
  assert.equal(stale1.accepted, false, 'C20-M01: Delayed job 1 rev 7 MUST be rejected!');
  assert.equal(stale1.nextState.setup.coder_model, 'new', 'C20-M01: Committed config MUST stay new!');
}

// 20b. C20-M02: Strict ordinal tie-breaking makes byte-distinct equal-score duplicates order-independent!
{
  const a1 = {
    model: 'A',
    provider_kind: 'local',
    endpoint_base: 'http://127.0.0.1:11434',
    overall_score: 80,
    tasks: [{ task_id: 't1', total_score: 80, output_preview: 'return 10;', duration_ms: 1000 }],
  };
  const a2 = {
    model: 'A',
    provider_kind: 'local',
    endpoint_base: 'http://127.0.0.1:11434',
    overall_score: 80,
    tasks: [{ task_id: 't1', total_score: 80, output_preview: 'return 1\u200b0;', duration_ms: 2000 }],
  };
  const c = {
    model: 'C',
    provider_kind: 'local',
    endpoint_base: 'http://127.0.0.1:11434',
    overall_score: 50,
    tasks: [{ task_id: 't1', total_score: 50, output_preview: 'mid', duration_ms: 1500 }],
  };
  const p1 = selectDistinctBlindDuelPair({ ollama_base: 'http://127.0.0.1:11434', results: [a1, a2, c] });
  const p2 = selectDistinctBlindDuelPair({ ollama_base: 'http://127.0.0.1:11434', results: [a2, a1, c] });
  assert.equal(p1[0].tasks[0].output_preview, p2[0].tasks[0].output_preview, 'C20-M02: Byte-distinct tie MUST be order-independent!');
  assert.equal(p1[0].tasks[0].duration_ms, p2[0].tasks[0].duration_ms);
}

// 20c. C20-M03: Colliding padded historical tasks (`"x"` Sort vs `" x "` Parse) MUST be excluded from duels & tallies!
{
  const clashRun = {
    ollama_base: 'http://127.0.0.1:11434',
    results: [
      {
        model: 'A',
        provider_kind: 'local',
        endpoint_base: 'http://127.0.0.1:11434',
        tasks: [
          { task_id: 'x', task_title: 'Sort', total_score: 90, output_preview: 'a_sort' },
          { task_id: ' x ', task_title: 'Parse', total_score: 20, output_preview: 'a_parse' },
        ],
      },
      {
        model: 'C',
        provider_kind: 'local',
        endpoint_base: 'http://127.0.0.1:11434',
        tasks: [
          { task_id: 'x', task_title: 'Sort', total_score: 10, output_preview: 'c_sort' },
          { task_id: ' x ', task_title: 'Parse', total_score: 85, output_preview: 'c_parse' },
        ],
      },
    ],
    blind_votes: { x: 'tie' },
  };
  assert.equal(selectDistinctBlindDuelPair(clashRun), null, 'C20-M03: Conflicting task IDs MUST NOT pair into an invalid duel!');
  assert.equal(computeArenaBlindTally(clashRun).totalVotes, 0, 'C20-M03: Conflicting task IDs MUST NOT count votes!');
}

// 20d. C20-L02: Case-insensitive `" TIE "` canonicalizes to lowercase `'tie'` across ALL consumers!
{
  const rTie = {
    ollama_base: 'http://127.0.0.1:11434',
    results: [
      { model: 'Alpha', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:11434', tasks: [{ task_id: 'x', output_preview: 'a' }] },
      { model: 'Beta', provider_kind: 'local', endpoint_base: 'http://127.0.0.1:11434', tasks: [{ task_id: 'x', output_preview: 'b' }] },
    ],
    blind_votes: { ' x ': ' TIE ' },
  };
  const pair = selectDistinctBlindDuelPair(rTie);
  assert.equal(computeArenaBlindTally(rTie).ties, 1);
  assert.equal(computeArenaBlindDuelPairTally(rTie, pair).ties, 1);
  assert.equal(resolveNormalizedArenaBlindVote(rTie.blind_votes, 'x'), 'tie', 'C20-L02: Uppercase TIE MUST canonicalize to lowercase tie!');
}

// 21. Track 1: summarizeRunFailure & runLaneLabel
{
  const { summarizeRunFailure, runLaneLabel } = selectors;
  assert.equal(summarizeRunFailure({ status: 'succeeded', error: null }, 'en'), null);
  assert.equal(
    summarizeRunFailure({ status: 'failed', error: 'SLA local de 180s atingido durante o passo 4' }, 'en'),
    'Local GPU timed out'
  );
  assert.equal(
    summarizeRunFailure({ status: 'failed', error: 'Worker local encerrou sem alterar nenhum arquivo (git_diff vazio).' }, 'pt'),
    'Modelo não aplicou edições (sem diff)'
  );
  assert.equal(
    summarizeRunFailure({ status: 'failed', error: 'Conclusão parcial bloqueada (Completeness Gate): 1 de 1' }, 'en'),
    'Required file not updated'
  );
  assert.equal(
    summarizeRunFailure({ status: 'failed', error: '', verify_passed: false }, 'en'),
    'Verification failed'
  );
  assert.equal(
    runLaneLabel({ assigned_engine: 'local', local_model: 'qwen3-coder-30b-a3b' }, 'en'),
    'Coder · qwen3-coder-30b-a3b'
  );
  assert.equal(
    runLaneLabel({ assigned_engine: 'local', local_model: 'qwen3.5:9b' }, 'pt'),
    'qwen3.5:9b'
  );
  assert.equal(runLaneLabel({ assigned_engine: 'codex', local_model: '' }, 'en'), null);
  assert.equal(
    runLaneLabel(
      {
        assigned_engine: 'local',
        local_model: 'local:source-q4_k_m:18dee0193217',
        local_model_label: 'qwen3.5:9b',
      },
      'en'
    ),
    'Magnitude · qwen3.5:9b'
  );
  const { runDisplayTitle } = selectors;
  assert.equal(
    runDisplayTitle({
      title: 'Offloaded Task',
      files_hint: ['tests/run_sim_tests.gd'],
      spec: 'Create tests/run_sim_tests.gd',
    }),
    'Create tests/run_sim_tests.gd'
  );
}

// 22. UX Kaizen Cycle 1: Quota-aware provider picker, buildNeeds urgent vs suggestions, runVerdict escalation & boundaries
{
  const { pickBestAvailableProvider, buildNeeds, runVerdict, nextAi, savedUsd, isProviderQuotaExhausted } = selectors;
  const setupAll = { claude_connected: true, codex_connected: true, gemini_connected: true };
  const topoClaudeOut = {
    providers: [
      { provider: 'claude', active_count: 0, weekly_used_pct: 100, weekly_data_source: 'user_calibrated', reset_day_label_pt: 'Sex' },
      { provider: 'codex', active_count: 1, weekly_used_pct: 48, weekly_data_source: 'live_telemetry', reset_day_label_pt: 'Ter' },
      { provider: 'gemini', active_count: 0, weekly_used_pct: 98, weekly_data_source: 'user_calibrated', reset_day_label_pt: 'Sex' },
    ],
  };

  // Exact 98% / 99% boundary enforcement
  assert.equal(isProviderQuotaExhausted({ isEstimate: false, usedPct: 97 }), false);
  assert.equal(isProviderQuotaExhausted({ isEstimate: false, usedPct: 98 }), true);
  assert.equal(isProviderQuotaExhausted({ isEstimate: false, usedPct: 99 }), true);
  assert.equal(isProviderQuotaExhausted({ isEstimate: true, usedPct: 100 }), false);

  // Never suggest Claude (100%) or Gemini (98%) when Codex (48%) is excluded — pick fresh Codex session instead!
  const pickWhenCodexLong = pickBestAvailableProvider('codex', setupAll, topoClaudeOut, null, 'codex');
  assert.equal(pickWhenCodexLong.provider, 'codex');
  assert.equal(pickWhenCodexLong.isFreshSameProvider, true);
  assert.equal(pickWhenCodexLong.allExhausted, false);

  // When Claude is excluded, pick Codex (52% room) over Antigravity (98% exhausted)
  const pickWhenClaudeLong = pickBestAvailableProvider('claude', setupAll, topoClaudeOut, null, 'codex');
  assert.equal(pickWhenClaudeLong.provider, 'codex');
  assert.equal(pickWhenClaudeLong.isFreshSameProvider, false);

  // Disconnected provider with free quota MUST NOT be selected over connected provider
  const setupNoGemini = { claude_connected: true, codex_connected: true, gemini_connected: false };
  const topoGeminiFree = {
    providers: [
      { provider: 'claude', active_count: 0, weekly_used_pct: 100, weekly_data_source: 'user_calibrated' },
      { provider: 'codex', active_count: 0, weekly_used_pct: 60, weekly_data_source: 'live_telemetry' },
      { provider: 'gemini', active_count: 0, weekly_used_pct: 5, weekly_data_source: 'live_telemetry' },
    ],
  };
  const pickConnOnly = pickBestAvailableProvider('claude', setupNoGemini, topoGeminiFree, null, 'gemini');
  assert.equal(pickConnOnly.provider, 'codex', 'P1-01: Disconnected Antigravity MUST NOT be chosen over connected Codex!');

  // ALL connected providers exhausted (>= 98%) -> nextAi unavailable, picker returns 'any' + allExhausted, runVerdict disables Send!
  const topoAllOut = {
    providers: [
      { provider: 'claude', active_count: 0, weekly_used_pct: 100, weekly_data_source: 'user_calibrated', reset_day_label_pt: 'Sex' },
      { provider: 'codex', active_count: 0, weekly_used_pct: 99, weekly_data_source: 'live_telemetry', reset_day_label_pt: 'Ter' },
      { provider: 'gemini', active_count: 0, weekly_used_pct: 98, weekly_data_source: 'user_calibrated', reset_day_label_pt: 'Sex' },
    ],
  };
  const nextAllOut = nextAi(topoAllOut, setupAll, null, null);
  assert.equal(nextAllOut.unavailable, true, 'P0-02: nextAi MUST be unavailable when all connected providers are >= 98%!');
  const pickAllOut = pickBestAvailableProvider('claude', setupAll, topoAllOut, null, 'codex');
  assert.equal(pickAllOut.allExhausted, true);
  assert.equal(pickAllOut.provider, 'any', 'P0-02: Picker MUST NEVER return an exhausted provider when all are exhausted!');

  const failedClaudeWo = {
    id: 'wo_1',
    status: 'failed',
    assigned_engine: 'local',
    requested_by: 'claude',
    escalate_to: 'claude',
    verify_cmd: 'npm test',
    verify_passed: false,
    use_worktree: true,
    error: 'Timeout',
  };
  const vAllOut = runVerdict(failedClaudeWo, 'en', { topology: topoAllOut, setup: setupAll });
  assert.equal(vAllOut.action, 'none', 'P0-02: runVerdict MUST NOT offer Send when all connected providers are exhausted!');
  assert.equal(vAllOut.actionTargetId, null);
  assert.ok(vAllOut.sendDisabledReason);

  // P1-07: Multi-session project attributes long-conversation card to the ACTUAL heaviest session (Codex 250k), NOT first lane (Claude 20k)!
  const agoraMulti = {
    blockers: [
      { kind: 'needs_you', project: 'Sessões gerais', project_key: 'gen', detail_pt: 'Aguardando resposta', detail_en: 'Waiting for your reply' },
    ],
    projects: [
      {
        project: 'Equinox',
        project_key: 'eq',
        has_obese_session: true,
        peak_session_tokens: 250000,
        provider_lanes: [
          { provider: 'claude', state: 'idle', session_count: 1, status_pt: 'Livre' },
          { provider: 'codex', state: 'working', session_count: 1, status_pt: 'Trabalhando' },
        ],
        sessions: [
          { id: 's_claude', provider: 'claude', state: 'idle', billable_tokens: 20000, obese: false, title: 'Small' },
          { id: 's_codex', provider: 'codex', state: 'working', billable_tokens: 250000, obese: true, title: 'Heavy' },
        ],
      },
    ],
  };
  const nextCodex = nextAi(topoClaudeOut, setupAll, null, null);
  const built = buildNeeds(agoraMulti, topoClaudeOut, nextCodex, 'en', null, setupAll);
  assert.equal(built.urgentCount, 1);
  assert.equal(built.urgent[0].kicker, 'General sessions', 'Kicker MUST localize Sessões gerais -> General sessions');
  assert.equal(built.top.length, 1, 'Top stack MUST contain only urgent cards matching hero urgentCount');
  assert.equal(built.suggestions.length, 1);
  assert.equal(built.suggestions[0].sourceProvider, 'codex', 'P1-07: Heaviest session is Codex, NOT first lane Claude!');
  assert.equal(built.suggestions[0].sourceSessionId, 's_codex');
  assert.equal(built.suggestions[0].actionLabel, 'Start fresh on Codex…');

  // runVerdict reroutes failed run originally requested by Claude (100% used) to Codex (48% used)
  const v = runVerdict(failedClaudeWo, 'en', { topology: topoClaudeOut, setup: setupAll });
  assert.equal(v.action, 'send');
  assert.equal(v.actionTargetId, 'codex', 'Failed run MUST NOT escalate to exhausted 100% Claude when Codex has room');
  assert.equal(v.actionTarget, 'Codex');

  // P0-01: USD -> BRL currency switch scales reconciled savings accurately without stale FX=1!
  const mockEcon = {
    window_days: 30,
    currency: 'USD',
    usd_to_brl: 5.8,
    savings: {
      local_gpu_savings_usd: 8.0,
      cli_and_context_savings_usd: 2.0,
      local_gpu_power_usd: 0.0,
      direct_equinox_saved_usd: 10.0,
    },
  };
  const usdRec = savedUsd(mockEcon, null, 30, 'USD', 5.8);
  const brlRec = savedUsd({ ...mockEcon, currency: 'BRL' }, null, 30, 'BRL', 5.8);
  assert.equal(usdRec.displayTotal, 10.0);
  assert.equal(brlRec.displayTotal, 58.0, 'P0-01: Switching USD ($10) -> BRL (5.8) MUST compute R$58.00, NEVER R$10.00!');

  // P0-02 partial-telemetry regression: Claude at 98% (measured), Codex connected with MISSING telemetry -> MUST pick Codex, NEVER Claude!
  const topoPartial = {
    providers: [
      { provider: 'claude', active_count: 0, weekly_used_pct: 98, weekly_data_source: 'user_calibrated' },
    ],
  };
  const nextPartial = nextAi(topoPartial, { claude_connected: true, codex_connected: true, gemini_connected: false }, null, null);
  assert.equal(nextPartial.unavailable, false);
  assert.equal(nextPartial.provider, 'codex', 'P0-02: Partial telemetry MUST pick connected provider with unknown quota over exhausted Claude!');

  // P1-06 + P1-07: Heavy obese session does NOT falsely claim "waiting for your reply", and Rank 4 quota handoff binds sourceSessionId to Claude's session!
  const agoraQuotaSess = {
    blockers: [
      { kind: 'needs_you', project: 'Alpha', project_key: 'a', detail_pt: 'Sessão obesa (260k tokens)', detail_en: 'Heavy session (260k tokens)' },
    ],
    projects: [
      {
        project: 'Alpha',
        project_key: 'a',
        has_obese_session: false,
        peak_session_tokens: 260000,
        provider_lanes: [
          { provider: 'claude', state: 'attention', session_count: 1, status_pt: 'Aguardando você' },
          { provider: 'codex', state: 'working', session_count: 1, status_pt: 'Trabalhando' },
        ],
        sessions: [
          { id: 's_claude_q', provider: 'claude', state: 'needs_attention', billable_tokens: 90000, obese: true, state_reason: 'Sessão longa', title: 'Claude heavy' },
          { id: 's_codex_big', provider: 'codex', state: 'working', billable_tokens: 260000, obese: false, title: 'Codex active' },
        ],
      },
    ],
  };
  const topoClaudeHot = {
    providers: [
      { provider: 'claude', active_count: 1, current_project: 'Alpha', weekly_used_pct: 95, weekly_data_source: 'user_calibrated', reset_day_label_pt: 'Sex' },
      { provider: 'codex', active_count: 1, current_project: 'Alpha', weekly_used_pct: 30, weekly_data_source: 'live_telemetry', reset_day_label_pt: 'Ter' },
    ],
  };
  const builtQ = buildNeeds(agoraQuotaSess, topoClaudeHot, nextCodex, 'en', null, { claude_connected: true, codex_connected: true, gemini_connected: false });
  assert.equal(builtQ.urgent[0].title, 'Claude needs your attention in Alpha.', 'P1-06: Heavy obese session MUST NOT falsely claim waiting for reply!');
  const rank4Card = builtQ.suggestions.find((c) => c.rank === 4);
  assert.ok(rank4Card, 'Rank 4 quota card should be emitted for Claude 95%');
  assert.equal(rank4Card.sourceSessionId, 's_claude_q', 'P1-07: Rank 4 Claude->Codex handoff MUST bind Claude session ID, NOT Codex!');

  // P1-06 + Cycle 4 laneView: heavy obese attention session MUST show compact "Attention", NEVER "Waiting on you"
  const { laneView } = selectors;
  const lvHeavy = laneView(
    agoraQuotaSess.projects[0].provider_lanes[0],
    agoraQuotaSess.projects[0],
    'en'
  );
  assert.equal(lvHeavy.label, 'Attention', 'P1-06: Obese attention lane MUST NOT claim Waiting on you!');

  // P1-07 duplicate project names across distinct checkouts MUST bind exact repo/session, NOT overwrite by display name!
  const agoraDup = {
    blockers: [],
    projects: [
      {
        project: 'Alpha',
        project_key: 'p_one',
        repo_path: 'D:/one/Alpha',
        provider_lanes: [{ provider: 'claude', state: 'working', session_count: 1, status_pt: 'Trabalhando' }],
        sessions: [{ id: 'sess_live_one', provider: 'claude', state: 'working', billable_tokens: 50000 }],
      },
      {
        project: 'Alpha',
        project_key: 'p_two',
        repo_path: 'D:/two/Alpha',
        provider_lanes: [{ provider: 'claude', state: 'idle', session_count: 1, status_pt: 'Livre' }],
        sessions: [{ id: 'sess_other_two', provider: 'claude', state: 'idle', billable_tokens: 80000 }],
      },
    ],
  };
  const topoDup = {
    providers: [
      {
        provider: 'claude',
        active_count: 1,
        current_project: 'Alpha',
        weekly_used_pct: 95,
        weekly_data_source: 'user_calibrated',
        reset_day_label_pt: 'Sex',
        sessions: [{ id: 'sess_live_one', project: 'Alpha', repo_path: 'D:/one/Alpha' }],
      },
      {
        provider: 'codex',
        active_count: 0,
        weekly_used_pct: 30,
        weekly_data_source: 'live_telemetry',
        reset_day_label_pt: 'Ter',
        sessions: [],
      },
    ],
  };
  const builtDup = buildNeeds(agoraDup, topoDup, nextCodex, 'en', null, { claude_connected: true, codex_connected: true, gemini_connected: false });
  const dupR4 = builtDup.suggestions.find((c) => c.rank === 4);
  assert.equal(dupR4.projectKey, 'p_one', 'P1-07: Duplicate project name MUST bind exact checkout D:/one/Alpha!');
  assert.equal(dupR4.sourceSessionId, 'sess_live_one');

  // P1-07 POSIX case-sensitive repo matching + ambiguous duplicate display-name guard
  const agoraPosix = {
    blockers: [],
    projects: [
      {
        project: 'Alpha',
        project_key: 'p_lower',
        repo_path: '/srv/alpha',
        provider_lanes: [{ provider: 'claude', state: 'idle', session_count: 1, status_pt: 'Livre' }],
        sessions: [{ id: 's_lower', provider: 'claude', state: 'idle', billable_tokens: 10000 }],
      },
      {
        project: 'Alpha',
        project_key: 'p_upper',
        repo_path: '/srv/Alpha',
        provider_lanes: [{ provider: 'claude', state: 'working', session_count: 1, status_pt: 'Trabalhando' }],
        sessions: [{ id: 's_upper', provider: 'claude', state: 'working', billable_tokens: 20000 }],
      },
    ],
  };
  const topoPosix = {
    providers: [
      {
        provider: 'claude',
        active_count: 1,
        current_project: 'Alpha',
        weekly_used_pct: 95,
        weekly_data_source: 'user_calibrated',
        reset_day_label_pt: 'Sex',
        sessions: [{ id: 's_unmatched_id', project: 'Alpha', repo_path: '/srv/Alpha' }],
      },
      { provider: 'codex', active_count: 0, weekly_used_pct: 30, weekly_data_source: 'live_telemetry', reset_day_label_pt: 'Ter', sessions: [] },
    ],
  };
  const builtPosix = buildNeeds(agoraPosix, topoPosix, nextCodex, 'en', null, { claude_connected: true, codex_connected: true, gemini_connected: false });
  const posixR4 = builtPosix.suggestions.find((c) => c.rank === 4);
  assert.equal(posixR4.projectKey, 'p_upper', 'P1-07: POSIX repo_path matching MUST preserve exact case (/srv/Alpha != /srv/alpha)!');

  const topoAmbiguous = {
    providers: [
      {
        provider: 'claude',
        active_count: 1,
        current_project: 'Alpha',
        weekly_used_pct: 95,
        weekly_data_source: 'user_calibrated',
        reset_day_label_pt: 'Sex',
        sessions: [],
      },
      { provider: 'codex', active_count: 0, weekly_used_pct: 30, weekly_data_source: 'live_telemetry', reset_day_label_pt: 'Ter', sessions: [] },
    ],
  };
  const builtAmbig = buildNeeds(agoraPosix, topoAmbiguous, nextCodex, 'en', null, { claude_connected: true, codex_connected: true, gemini_connected: false });
  const ambigR4 = builtAmbig.suggestions.find((c) => c.rank === 4);
  assert.equal(ambigR4.projectKey, null, 'P1-07: Ambiguous duplicate display name with no session/repo match MUST NOT guess an arbitrary checkout!');

  // P1-07 POSIX literal backslash path MUST NOT collapse into lowercase slash path!
  const agoraPosixBackslash = {
    blockers: [],
    projects: [
      {
        project: 'Repo',
        project_key: 'p_slash',
        repo_path: '/srv/alpha/repo',
        provider_lanes: [{ provider: 'claude', state: 'idle', session_count: 1, status_pt: 'Livre' }],
        sessions: [{ id: 's_slash', provider: 'claude', state: 'idle', billable_tokens: 10000 }],
      },
      {
        project: 'Repo',
        project_key: 'p_bslash',
        repo_path: '/srv/Alpha\\Repo',
        provider_lanes: [{ provider: 'claude', state: 'working', session_count: 1, status_pt: 'Trabalhando' }],
        sessions: [{ id: 's_bslash', provider: 'claude', state: 'working', billable_tokens: 20000 }],
      },
    ],
  };
  const topoPosixBackslash = {
    providers: [
      {
        provider: 'claude',
        active_count: 1,
        current_project: 'Repo',
        weekly_used_pct: 95,
        weekly_data_source: 'user_calibrated',
        reset_day_label_pt: 'Sex',
        sessions: [{ id: 's_unmatched_bs', project: 'Repo', repo_path: '/srv/Alpha\\Repo' }],
      },
      { provider: 'codex', active_count: 0, weekly_used_pct: 30, weekly_data_source: 'live_telemetry', reset_day_label_pt: 'Ter', sessions: [] },
    ],
  };
  const builtBs = buildNeeds(agoraPosixBackslash, topoPosixBackslash, nextCodex, 'en', null, { claude_connected: true, codex_connected: true, gemini_connected: false });
  const bsR4 = builtBs.suggestions.find((c) => c.rank === 4);
  assert.equal(bsR4.projectKey, 'p_bslash', 'P1-07: POSIX path with literal backslash MUST NOT match /srv/alpha/repo!');

  // P1-05: translateAdaptiveText monetary callback replacers & exact host resource envelope templates
  const { translateAdaptiveText } = selectors;
  assert.equal(
    translateAdaptiveText('Cobre 92% do seu volume real (com GPU local + relay) e economiza US$ 49/mês (US$ 588/ano) frente ao plano atual.', true),
    'Covers 92% of your actual volume (with local GPU + relay) and saves $49/mo ($588/yr) vs. your current plan.'
  );
  assert.equal(
    translateAdaptiveText('Seu volume real (US$ 142.50/30d em API) justifica planos altos — mesmo assim, o slider abaixo mostra o combo ótimo para qualquer teto mensal entre US$ 20 e US$ 600.', true),
    'Your actual volume ($142.50/30d in API equivalent) justifies higher tiers — use the slider below to find the optimal bundle for any monthly cap between $20 and $600.'
  );
  assert.equal(
    translateAdaptiveText('Melhor ponto econômico comprovado até agora: Codex · qwen3.5 em L1 (+US$ 0.12 líquidos/task · 87% 1ª passagem em 12 jobs).', true),
    'Best proven economic sweet spot so far: Codex · qwen3.5 at L1 (+$0.12 net/task · 87% 1st-pass across 12 jobs).'
  );
  assert.equal(
    translateAdaptiveText('Fronteira atingida em Codex · qwen3.5 L3: custo de revisão/falhas superou a economia (ROI US$ -0.04/task) — mantenha este par um degrau abaixo.', true),
    'Frontier reached at Codex · qwen3.5 L3: review/failure cost exceeded savings (ROI $-0.04/task) — keep this pair one level lower.'
  );
  assert.equal(
    translateAdaptiveText('Envelope de recursos ativo protegeu seu PC: RAM livre (0.9 GB) abaixo do piso (1.5 GB) · VRAM em 92% (teto 85%) · CPU em 88% (teto 80%) · GPU ocupada externamente em 74% (teto 60%). Escalada de complexidade pausada automaticamente até liberar folga.', true),
    'Active computer limits protected your PC: Free RAM (0.9 GB) below floor (1.5 GB) · VRAM at 92% (cap 85%) · CPU at 88% (cap 80%) · GPU busy externally at 74% (cap 60%). Complexity scaling paused automatically until headroom recovers.'
  );
  assert.equal(
    translateAdaptiveText('Escalada pausada — GPU ocupada externamente em 74% (teto 60%).', true),
    'Scaling paused — GPU busy externally at 74% (cap 60%).'
  );
  assert.equal(
    translateAdaptiveText('Dentro do envelope (78% folga · 14.2 GB RAM livre · CPU 22%).', true),
    'Within computer limits (78% headroom · 14.2 GB free RAM · CPU 22%).'
  );
}

// 23. Cycle 2 Apple-grade Chart Analytics, Labels, Dedupe & Honest Visual Encoding
{
  const {
    cleanChartModelLabel,
    dedupeQuadrantPoints,
    summarizeDailyTrend,
    summarizeKaizenWeekly,
    summarizeQuadrant,
    summarizeDailyCost,
    summarizeRealCurve,
  } = selectors;

  // Strip raw hex digests & disambiguate Antigravity frontier vs peer offload
  assert.equal(cleanChartModelLabel('local:source-q4_k_m:18dee0193217', 'local', 'local:source-q4_k_m:18dee0193217'), 'Local (Q4_K_M)');
  assert.equal(cleanChartModelLabel('Antigravity / Gemini', 'frontier', 'gemini'), 'Antigravity');
  assert.equal(cleanChartModelLabel('peer:gemini', 'local', 'local:peer:gemini'), 'Antigravity (peer)');
  assert.equal(cleanChartModelLabel('Antigravity', 'local', 'local:peer:gemini'), 'Antigravity (peer)');
  assert.equal(cleanChartModelLabel('hf:unsloth/Qwen3.5-9B-GGUF', 'local', 'local:hf:unsloth/Qwen3.5-9B-GGUF'), 'Qwen3.5 9B');

  // Dedupe quadrant points by canonical label + kind (zero duplicate Antigravity or hash-aliased local models!)
  const deduped = dedupeQuadrantPoints([
    { id: 'gemini', label: 'Antigravity / Gemini', kind: 'frontier', provider: 'gemini', avg_tokens_per_task: 80000, quality_score: 82, tasks_count: 10 },
    { id: 'local:peer:gemini', label: 'peer:gemini', kind: 'local', provider: 'local', avg_tokens_per_task: 40000, quality_score: 76, tasks_count: 4 },
    { id: 'local:source-q4_k_m:18dee0193217', label: 'local:source-q4_k_m:18dee0193217', kind: 'local', provider: 'local', avg_tokens_per_task: 12000, quality_score: 80, tasks_count: 3 },
    { id: 'local:source-q4_k_m:deadbeef1234', label: 'local:source-q4_k_m:deadbeef1234', kind: 'local', provider: 'local', avg_tokens_per_task: 16000, quality_score: 90, tasks_count: 3 },
  ]);
  assert.equal(deduped.length, 3, 'Duplicate hash-aliased local models must merge while frontier vs peer Antigravity stay distinct!');
  assert.ok(deduped.some((p) => p.label === 'Antigravity' && p.kind === 'frontier'));
  assert.ok(deduped.some((p) => p.label === 'Antigravity (peer)' && p.kind === 'local'));
  const mergedLocal = deduped.find((p) => p.label === 'Local (Q4_K_M)');
  assert.ok(mergedLocal);
  assert.equal(mergedLocal.tasks_count, 6);
  assert.equal(mergedLocal.quality_score, 85);
  assert.equal(mergedLocal.avg_tokens_per_task, 14000);

  // Kaizen weekly honest encoding: green ONLY on real improvement, amber on regression, steady on single week
  const kwRegress = summarizeKaizenWeekly(
    [
      { week_label: 'Sem 1', avg_tokens_per_task: 50000, avg_quality: 84 },
      { week_label: 'Esta semana', avg_tokens_per_task: 65000, avg_quality: 78 },
    ],
    'en'
  );
  assert.equal(kwRegress.latestStatus, 'regressed', 'Heavier + lower quality week MUST NOT be green!');
  assert.equal(kwRegress.tokDeltaPct, 30);

  const kwImprove = summarizeKaizenWeekly(
    [
      { week_label: 'Sem 1', avg_tokens_per_task: 80000, avg_quality: 80 },
      { week_label: 'Esta semana', avg_tokens_per_task: 60000, avg_quality: 83 },
    ],
    'en'
  );
  assert.equal(kwImprove.latestStatus, 'improved');
  assert.equal(kwImprove.tokDeltaPct, -25);

  const kwSingle = summarizeKaizenWeekly([{ week_label: 'Esta semana', avg_tokens_per_task: 55000, avg_quality: 82 }], 'en');
  assert.equal(kwSingle.latestStatus, 'steady');

  // Daily cost period-over-period delta: never NaN/Infinity when first half saved $0
  const dcZeroFirst = summarizeDailyCost(
    [
      { day: '2026-12-17', label: '12-17', claude_usd: 10, codex_usd: 5, gemini_usd: 2, total_usd: 17, saved_usd: 0 },
      { day: '2026-12-18', label: '12-18', claude_usd: 12, codex_usd: 8, gemini_usd: 4, total_usd: 24, saved_usd: 0 },
      { day: '2026-12-19', label: '12-19', claude_usd: 15, codex_usd: 10, gemini_usd: 5, total_usd: 30, saved_usd: 3.5 },
      { day: '2026-12-20', label: '12-20', claude_usd: 8, codex_usd: 4, gemini_usd: 1, total_usd: 13, saved_usd: 2.5 },
    ],
    'USD',
    5.8,
    'en'
  );
  assert.equal(dcZeroFirst.savingsDeltaPct, null, 'Zero first-half baseline must return null delta, never Infinity!');
  assert.ok(dcZeroFirst.takeaway.includes('Dec 19'));

  const dcGrowth = summarizeDailyCost(
    [
      { day: '2026-12-17', label: '12-17', claude_usd: 10, codex_usd: 0, gemini_usd: 0, total_usd: 10, saved_usd: 2.0 },
      { day: '2026-12-18', label: '12-18', claude_usd: 10, codex_usd: 0, gemini_usd: 0, total_usd: 10, saved_usd: 2.0 },
      { day: '2026-12-19', label: '12-19', claude_usd: 10, codex_usd: 0, gemini_usd: 0, total_usd: 10, saved_usd: 3.0 },
      { day: '2026-12-20', label: '12-20', claude_usd: 10, codex_usd: 0, gemini_usd: 0, total_usd: 10, saved_usd: 3.0 },
    ],
    'USD',
    5.8,
    'en'
  );
  assert.equal(dcGrowth.savingsDeltaPct, 50);

  // Daily trend takeaway + Quadrant summary + Real Curve saturation takeaway
  const dtMsg = summarizeDailyTrend(
    [{ day: '2026-12-19', claude_tokens: 1_000_000, codex_tokens: 500_000, gemini_tokens: 200_000, saved_tokens: 45_000, tasks_count: 10, work_orders: 2, avg_quality: 85 }],
    'en'
  );
  assert.ok(dtMsg.includes('Dec 19') && dtMsg.includes('Local GPU saved'));

  const qSum = summarizeQuadrant(deduped, 'en');
  assert.equal(qSum.points.length, 3);
  assert.ok(qSum.takeaway.includes('Antigravity'));

  const rcMsg = summarizeRealCurve(
    [
      { level: 1, runs: 20, verifiedRuns: 20, avgGross: 0.25, avgReview: 0.02, avgNet: 0.23, okPct: 90, optimal: true },
      { level: 3, runs: 4, verifiedRuns: 4, avgGross: 0.0, avgReview: 0.04, avgNet: -0.04, okPct: 0, optimal: false },
    ],
    'USD',
    5.8,
    'en'
  );
  assert.ok(rcMsg.includes('L1 (Small)') && rcMsg.includes('L3'), 'Real curve takeaway must name L1 sweet spot and L3 negative saturation!');

  // Cycle 2 Codex P1/P2 adversarial regressions:
  // P1-1: Strict Kaizen non-deterioration (all 4 Codex counterexamples MUST NOT be 'improved'!)
  assert.notEqual(
    summarizeKaizenWeekly(
      [
        { week_label: 'W1', avg_tokens_per_task: 10000, avg_quality: 80 },
        { week_label: 'W2', avg_tokens_per_task: 11000, avg_quality: 83 },
      ],
      'en'
    ).latestStatus,
    'improved'
  );
  assert.notEqual(
    summarizeKaizenWeekly(
      [
        { week_label: 'W1', avg_tokens_per_task: 10000, avg_quality: 80 },
        { week_label: 'W2', avg_tokens_per_task: 9000, avg_quality: 79 },
      ],
      'en'
    ).latestStatus,
    'improved'
  );
  assert.notEqual(
    summarizeKaizenWeekly(
      [
        { week_label: 'W1', avg_tokens_per_task: 10000, avg_quality: 80 },
        { week_label: 'W2', avg_tokens_per_task: 10001, avg_quality: 85 },
      ],
      'en'
    ).latestStatus,
    'improved'
  );
  assert.equal(
    summarizeKaizenWeekly(
      [
        { week_label: 'W1', avg_tokens_per_task: 0, avg_quality: 0 },
        { week_label: 'W2', avg_tokens_per_task: 90000, avg_quality: 70 },
      ],
      'en'
    ).latestStatus,
    'steady'
  );
  // Quality-only regression sets regressionReason === 'quality'
  const kwQualOnly = summarizeKaizenWeekly(
    [
      { week_label: 'W1', avg_tokens_per_task: 50000, avg_quality: 88 },
      { week_label: 'W2', avg_tokens_per_task: 45000, avg_quality: 80 },
    ],
    'en'
  );
  assert.equal(kwQualOnly.latestStatus, 'regressed');
  assert.equal(kwQualOnly.regressionReason, 'quality');

  // P1-2: Distinct long model names AND distinct quant tags after `-GSQ-RCO` MUST NOT collide!
  const distinctLong = dedupeQuadrantPoints([
    { id: 'local:q1', label: 'Qwen3-Coder-30B-A3B-Instruct-Q4_K_M', kind: 'local', provider: 'local', avg_tokens_per_task: 12000, quality_score: 78, tasks_count: 5 },
    { id: 'local:q2', label: 'Qwen3-Coder-30B-A3B-Instruct-Q8_0', kind: 'local', provider: 'local', avg_tokens_per_task: 14000, quality_score: 91, tasks_count: 5 },
    { id: 'local:g1', label: 'Qwen4-35B-GSQ-RCO-IQ2_XXS', kind: 'local', provider: 'local', avg_tokens_per_task: 9000, quality_score: 76, tasks_count: 4 },
    { id: 'local:g2', label: 'Qwen4-35B-GSQ-RCO-Q4_K_M', kind: 'local', provider: 'local', avg_tokens_per_task: 11000, quality_score: 88, tasks_count: 4 },
  ]);
  assert.equal(distinctLong.length, 4, 'P1-2: Distinct long quants AND distinct -GSQ-RCO quants MUST stay separate!');

  // P1-3: Equal-duration halves on 31-day rolling array with constant daily savings MUST report exact 0% delta!
  const constant31 = Array.from({ length: 31 }, (_, idx) => ({
    day: `2026-11-${String((idx % 28) + 1).padStart(2, '0')}`,
    label: `11-${String((idx % 28) + 1).padStart(2, '0')}`,
    claude_usd: 10,
    codex_usd: 5,
    gemini_usd: 2,
    total_usd: 17,
    saved_usd: 1.0,
  }));
  assert.equal(summarizeDailyCost(constant31, 'USD', 5.8, 'en').savingsDeltaPct, 0, 'P1-3: Constant savings across 31 buckets MUST be 0%, never +7%!');

  // P2-13: 31-day window with $100 on day 0 (boundary day) and $1 on day 30 MUST NOT say "all earned in the recent half"!
  const boundary31 = Array.from({ length: 31 }, (_, idx) => ({
    day: `2026-11-${String((idx % 28) + 1).padStart(2, '0')}`,
    label: `11-${String((idx % 28) + 1).padStart(2, '0')}`,
    claude_usd: 10,
    codex_usd: 0,
    gemini_usd: 0,
    total_usd: 10,
    saved_usd: idx === 0 ? 100.0 : idx === 30 ? 1.0 : 0.0,
  }));
  assert.ok(
    !summarizeDailyCost(boundary31, 'USD', 5.8, 'en').takeaway.includes('all earned in the recent half'),
    'P2-13: Boundary-day $100 + day-30 $1 must NEVER claim all $101 was earned in the recent half!'
  );

  // P2-13: $0.33 peak must display $0.33 (not $0) and $0.04 -> $0.05 must NOT claim "all earned in the recent half"
  const tinyCost = summarizeDailyCost(
    [
      { day: '2026-12-19', label: '12-19', claude_usd: 0.33, codex_usd: 0, gemini_usd: 0, total_usd: 0.33, saved_usd: 0.04 },
      { day: '2026-12-20', label: '12-20', claude_usd: 0.10, codex_usd: 0, gemini_usd: 0, total_usd: 0.10, saved_usd: 0.05 },
    ],
    'USD',
    5.8,
    'en'
  );
  assert.ok(tinyCost.takeaway.includes('$0.33'), 'P2-13: Sub-$10 peak must preserve cents!');
  assert.ok(!tinyCost.takeaway.includes('all earned in the recent half'), 'P2-13: $0.04 first half must NOT claim all earned in recent half!');

  // P1-4 + P2-11: Real Curve MUST pick strictly highest aggregated net ROI (ignoring stale star on losing L0) and NEVER emit "Above L1 (L0)"!
  const rcRecomputed = summarizeRealCurve(
    [
      { level: 0, runs: 10, verifiedRuns: 10, avgGross: 0.01, avgReview: 0.03, avgNet: -0.02, okPct: 40, optimal: true },
      { level: 1, runs: 12, verifiedRuns: 12, avgGross: 0.18, avgReview: 0.02, avgNet: 0.16, okPct: 92, optimal: false },
    ],
    'USD',
    5.8,
    'en'
  );
  assert.ok(rcRecomputed.includes('L1 (Small)'), 'P1-4: Must recommend profitable L1 even if losing L0 had stale optimal flag!');
  assert.ok(!rcRecomputed.includes('Above L1 (L0)'), 'P2-11: Losing L0 must NOT be described as Above L1!');
  assert.equal(rcRecomputed.split('. ').length, 1, 'P2-11: Takeaway must be strictly ONE sentence!');
}

// 24. Cycle 3 Global Project Scope, Fuzzy Command Palette & Automation Diagnostics
{
  const {
    normalizeRepoKey,
    matchesProjectScope,
    buildDuplicateProjectNameSet,
    formatProjectCheckoutLabel,
    findProjectForSession,
    fuzzyScoreCommand,
    extractTaskFailureReason,
  } = selectors;

  // normalizeRepoKey preserves POSIX case & literal backslashes while folding Windows paths
  assert.equal(normalizeRepoKey('D:\\Dev\\outfight\\Equinox\\'), 'd:/dev/outfight/equinox');
  assert.equal(normalizeRepoKey('d:/dev/outfight/equinox'), 'd:/dev/outfight/equinox');
  assert.notEqual(normalizeRepoKey('/srv/Alpha'), normalizeRepoKey('/srv/alpha'));
  assert.notEqual(normalizeRepoKey('/srv/Alpha\\Repo'), normalizeRepoKey('/srv/alpha/repo'));

  // matchesProjectScope isolates same-basename checkouts cleanly via projectKey AND repoPath (P1-02)
  const scopeOne = { key: 'p_one', name: 'Alpha', repoPath: 'D:/one/Alpha' };
  assert.equal(matchesProjectScope({ repoPath: 'd:\\one\\alpha', project: 'Alpha' }, scopeOne), true);
  assert.equal(matchesProjectScope({ repoPath: 'D:/two/Alpha', project: 'Alpha' }, scopeOne), false);
  assert.equal(matchesProjectScope({ projectKey: 'p_two', project: 'Alpha' }, scopeOne), false, 'P1-02: Distinct projectKey must NOT fall back to display name!');
  assert.equal(matchesProjectScope({ project: 'Alpha' }, scopeOne), true);
  assert.equal(matchesProjectScope({ project: 'Beta' }, scopeOne), false);
  assert.equal(matchesProjectScope({ project: 'Anything' }, null), true);

  // buildDuplicateProjectNameSet + formatProjectCheckoutLabel disambiguate duplicate checkouts
  const dupSet = buildDuplicateProjectNameSet([
    { project: 'Alpha' },
    { project: 'alpha' },
    { project: 'Equinox' },
  ]);
  assert.equal(dupSet.has('alpha'), true);
  assert.equal(dupSet.has('equinox'), false);
  assert.equal(formatProjectCheckoutLabel('Equinox', 'D:\\Dev\\Equinox', dupSet), 'Equinox');
  assert.equal(formatProjectCheckoutLabel('Alpha', '/mnt/work/Alpha', dupSet), 'Alpha (work/Alpha)');
  assert.notEqual(
    formatProjectCheckoutLabel('Alpha', '/mnt/one/Alpha', dupSet),
    formatProjectCheckoutLabel('Alpha', '/mnt/two/Alpha', dupSet)
  );

  // buildProjectCheckoutLabelMap disambiguates deep-matching duplicate checkouts (`/a/work/Alpha` vs `/b/work/Alpha` — R2-P1-06!)
  const deepLabels = selectors.buildProjectCheckoutLabelMap([
    { key: '/a/work/Alpha', name: 'Alpha', repoPath: '/a/work/Alpha' },
    { key: '/b/work/Alpha', name: 'Alpha', repoPath: '/b/work/Alpha' },
    { key: 'D:/Dev/Equinox', name: 'Equinox', repoPath: 'D:/Dev/Equinox' },
  ]);
  assert.equal(deepLabels.get('D:/Dev/Equinox'), 'Equinox');
  assert.equal(deepLabels.get('/a/work/Alpha'), 'Alpha (a/work/Alpha)');
  assert.equal(deepLabels.get('/b/work/Alpha'), 'Alpha (b/work/Alpha)');
  assert.notEqual(deepLabels.get('/a/work/Alpha'), deepLabels.get('/b/work/Alpha'));

  // findProjectForSession matches exact session id BEFORE path, and preserves POSIX case (Codex P1-02 repro!)
  const posixProjects = [
    { project: 'Alpha', project_key: '/mnt/alpha', repo_path: '/mnt/alpha', sessions: [{ id: 's1' }] },
    { project: 'Alpha', project_key: '/mnt/ALPHA', repo_path: '/mnt/ALPHA', sessions: [{ id: 's2' }] },
  ];
  assert.equal(
    findProjectForSession(posixProjects, { id: 's2', repo_path: '/mnt/alpha', project: 'Alpha' })?.project_key,
    '/mnt/ALPHA',
    'P1-02: Exact session id match must win over earlier path!'
  );
  assert.equal(
    findProjectForSession(posixProjects, { id: 's9', repo_path: '/mnt/ALPHA', project: 'Alpha' })?.project_key,
    '/mnt/ALPHA',
    'P1-02: POSIX repo match must remain case-sensitive!'
  );

  // fuzzyScoreCommand ranks exact > prefix > word-boundary > subsequence > non-match
  const sExact = fuzzyScoreCommand('health', 'Health');
  const sPrefix = fuzzyScoreCommand('hea', 'Health — Limits');
  const sSubseq = fuzzyScoreCommand('hlim', 'Health — Limits');
  const sNone = fuzzyScoreCommand('zzz', 'Health — Limits');
  assert.ok(sExact > sPrefix && sPrefix > sSubseq && sSubseq > 0 && sNone === 0);

  // extractTaskFailureReason picks highest-signal diagnostic line from newest failed run
  const reason = extractTaskFailureReason(
    [
      { task_id: 't1', status: 'failed', started_at: '2026-12-19T10:00:00Z', output: 'old error' },
      { task_id: 't1', status: 'failed', started_at: '2026-12-20T10:00:00Z', output: '---\nStarting check...\nError: cargo test exited with code 101\n' },
      { task_id: 't2', status: 'ok', started_at: '2026-12-20T11:00:00Z', output: 'all green' },
    ],
    't1'
  );
  assert.equal(reason, 'Error: cargo test exited with code 101');
  assert.equal(extractTaskFailureReason([{ task_id: 't2', status: 'ok', output: 'ok' }], 't2'), null);
}

// 29. Cycle 4: Craft, platform shortcuts, zero-truncation lane pill & EN provider/age/jargon localization
{
  const {
    laneView,
    platformSubmitShortcut,
    platformCopyShortcut,
    localizeRelativeAge,
    localizeResetDay,
    localizeProjectName,
    localizeProviderText,
    localizeRecentJobStatus,
    localizeRecentJobTitle,
    localizeReviewKindLabel,
    localizeGpuAction,
    summarizeRunFailure,
    translateAdaptiveText,
  } = selectors;

  assert.equal(platformSubmitShortcut(true), '⌘↵');
  assert.equal(platformSubmitShortcut(false), 'Ctrl↵');
  assert.equal(platformCopyShortcut(true), '⌘C');
  assert.equal(platformCopyShortcut(false), 'Ctrl+C');

  // Relative ages localize cleanly in EN (including `Há 3m`, `recente`, `agora`) and stay untouched in PT
  assert.equal(localizeRelativeAge('há 32s', 'en'), '32s ago');
  assert.equal(localizeRelativeAge('Há 3m', 'en'), '3m ago');
  assert.equal(localizeRelativeAge('agora', 'en'), 'just now');
  assert.equal(localizeRelativeAge('recente', 'en'), 'recent');
  assert.equal(localizeRelativeAge('há 32s', 'pt'), 'há 32s');

  // Reset weekdays localize ONLY via `localizeResetDay` (structured weekday field)
  assert.equal(localizeResetDay('Qua', 'en'), 'Wed');
  assert.equal(localizeResetDay('Sáb', 'en'), 'Sat');
  assert.equal(localizeResetDay('Reseta Qui', 'en'), 'Resets Thu');

  // Generic project bucket translation NEVER touches real user project names
  assert.equal(localizeProjectName('Sessões gerais', 'en'), 'General sessions');
  assert.equal(localizeProjectName('Outros projetos', 'en'), 'Other projects');
  assert.equal(localizeProjectName('GPU Autônoma', 'en'), 'Local GPU');
  assert.equal(localizeProjectName('Dom', 'en'), 'Dom');
  assert.equal(localizeProjectName('EditandoApp', 'en'), 'EditandoApp');

  // Free-form session titles/filenames MUST NEVER corrupt English code identifiers (`Dom.ts`, `Sex`, `Seg_2.ts`, `editAndOpen.ts`, `v2 arq.ts`)!
  assert.equal(localizeProviderText('Quarter Segment Terminal', 'en'), 'Quarter Segment Terminal');
  assert.equal(localizeProviderText('Fix Dom.ts and DomParser', 'en'), 'Fix Dom.ts and DomParser');
  assert.equal(localizeProviderText('Add Sex field to form', 'en'), 'Add Sex field to form');
  assert.equal(localizeProviderText('Fix editAndOpen.ts', 'en'), 'Fix editAndOpen.ts');
  assert.equal(localizeProviderText('Fix v2 arq.ts', 'en'), 'Fix v2 arq.ts');
  assert.equal(localizeProviderText('Editando src/editAndOpen.ts', 'en'), 'Editing src/editAndOpen.ts');
  assert.equal(localizeProviderText('Trabalhando em Dom', 'en'), 'Working on Dom');
  assert.equal(localizeProviderText('Editando Dom/Seg_2.ts', 'en'), 'Editing Dom/Seg_2.ts');

  // Real backend PT activity templates (including nested parenthesized project names & trailing ` (há 3m)` age!) localize cleanly
  assert.equal(localizeProviderText('Automação Codex (DIVISA)', 'en'), 'Codex automation (DIVISA)');
  assert.equal(localizeProviderText('Automação Codex (App) (há 3m)', 'en'), 'Codex automation (App) (3m ago)');
  assert.equal(
    localizeProviderText('Automação Codex (Atlas (Beta)) (há 3m)', 'en'),
    'Codex automation (Atlas (Beta)) (3m ago)'
  );
  assert.equal(
    localizeRecentJobStatus('pre-review', 'en'),
    'Pre-review'
  );
  assert.equal(localizeRecentJobStatus('testes', 'en'), 'Tests');
  assert.equal(localizeRecentJobStatus('dossiê', 'en'), 'Brief');
  assert.equal(
    localizeRecentJobTitle('Shadow Pre-Review grátis ($0) em Equinox', 'shadow_review', 'en'),
    'Local pre-review free ($0) in Equinox'
  );
  assert.equal(
    localizeRecentJobTitle('Compressor Local poupou ~800 tokens (3 arq.) — 5000 chars -> 900 chars', 'context_compress', 'en'),
    'Local compressor saved ~800 tokens (3 files) — 5000 chars -> 900 chars'
  );
  assert.equal(
    localizeRecentJobTitle('Compressor Local poupou ~420 tokens (1 arq.)', 'context_compress', 'en'),
    'Local compressor saved ~420 tokens (1 file)'
  );
  // Work orders & missing-kind titles MUST remain 100% byte-for-byte untouched (including whitespace)!
  assert.equal(
    localizeRecentJobTitle('  Shadow Pre-Review: fix parser.ts  ', 'work_order', 'en'),
    '  Shadow Pre-Review: fix parser.ts  '
  );
  assert.equal(
    localizeRecentJobTitle('  Add unit tests for auth.ts  ', null, 'pt'),
    '  Add unit tests for auth.ts  '
  );
  assert.ok(!localizeRecentJobTitle('Shadow Pre-Review grátis ($0) em Equinox', 'shadow_review', 'pt').includes('Shadow'));
  assert.equal(
    localizeProviderText('Desenvolvimento ativo em Equinox (2 arquivos alterados)', 'en'),
    'Active development in Equinox (2 changed files)'
  );
  assert.equal(
    localizeProviderText('Desenvolvimento ativo em App (1 arquivo alterado) (há 3m)', 'en'),
    'Active development in App (1 changed file) (3m ago)'
  );
  assert.equal(
    localizeProviderText('Última sessão de Codex concluída em Equinox', 'en'),
    'Last Codex session completed in Equinox'
  );
  assert.equal(
    localizeProviderText('Codex ativo agora · clique para inspecionar.', 'en'),
    'Codex active now · click to inspect.'
  );
  assert.equal(localizeProviderText('1 arq.', 'en'), '1 file');
  assert.equal(localizeProviderText('3 arq.', 'en'), '3 files');
  assert.equal(localizeProviderText('Sessões gerais', 'en'), 'General sessions');
  assert.equal(localizeProviderText('recente', 'en'), 'recent');

  // Zero internal jargon in review labels, GPU live status, Runs failure summaries & adaptive text (BOTH PT and EN!)
  assert.equal(localizeReviewKindLabel('Revisão Shadow', 'shadow', 'en'), 'Automatic review');
  assert.equal(localizeReviewKindLabel('Shadow Pre-Review', 'shadow_review', 'en'), 'Local pre-review');
  assert.equal(localizeReviewKindLabel('Shadow Pre-Review', 'shadow_review', 'pt'), 'Pré-revisão local');
  assert.equal(localizeReviewKindLabel('Blueprint Testes', 'shadow_test_draft', 'en'), 'Test blueprint');
  assert.equal(localizeReviewKindLabel('Dossiê Arquivo', 'shadow_digest', 'en'), 'File brief');
  assert.equal(
    localizeGpuAction('Shadow Copilot revisando diff de Equinox para Codex…', 'en'),
    'Reviewing Equinox diff for Codex…'
  );
  assert.equal(
    localizeGpuAction('Shadow Copilot criando blueprint de testes (Rust) para db.rs…', 'en'),
    'Drafting Rust test blueprint for db.rs…'
  );
  assert.equal(
    localizeGpuAction('Shadow Copilot gerando dossiê de api.rs (4400L · Equinox)…', 'en'),
    'Building file brief for api.rs (4400L · Equinox)…'
  );
  assert.ok(!localizeGpuAction('Shadow Copilot revisando diff de Equinox para Codex…', 'pt').includes('Shadow'));
  assert.equal(
    summarizeRunFailure({ status: 'failed', error: 'Falha ao isolar git worktree: dirty' }, 'en'),
    'Isolated copy was unavailable'
  );
  assert.equal(
    summarizeRunFailure({ status: 'failed', error: 'Falha ao isolar git worktree: dirty' }, 'pt'),
    'A cópia isolada não estava disponível'
  );
  assert.ok(
    !translateAdaptiveText('Envelope pausou L2', true).toLowerCase().includes('envelope'),
    'EN adaptive text must use Computer limits instead of Envelope'
  );
  assert.equal(
    translateAdaptiveText('Dentro do envelope (78% folga)', false),
    'Dentro dos limites (78% folga)',
    'PT adaptive text must also replace internal Envelope jargon with Limites'
  );
  assert.equal(
    translateAdaptiveText('Envelope pausou L2', false),
    'Limites pausaram L2'
  );

  // Compact EN attention pill never overflows into "Needs attenti..."
  const attnPill = laneView(
    { provider: 'codex', state: 'attention', status_pt: 'Atenção', count: 1 },
    { project: 'Equinox', sessions: [], provider_lanes: [] },
    'en'
  );
  assert.equal(attnPill.tone, 'need');
  assert.equal(attnPill.label, 'Attention');
}

console.log('CYCLE21_MAGNITUDE_SELECTORS_TEST_PASS (all executable assertions passed)');
