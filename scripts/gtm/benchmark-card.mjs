#!/usr/bin/env node
/**
 * Equinox Reproducible Local GPU Benchmark & Shareable Card Generator (Stage 4 GTM Automation #2)
 *
 * ZERO UNTRUSTED CODE EXECUTION:
 *   Both verification tasks evaluate LLM output strictly as structured data (JSON parsing +
 *   exact structural / deterministic line-patch assertions — zero `eval`, zero `node:vm`, zero child execution!).
 *   1) Surgical `replace_lines` bugfix specification (mirrors Equinox's exact local coder tool contract).
 *   2) Exact MCP JSON config refactor (deep structural equality check with no stray keys).
 *
 * Security controls:
 *   - Strict CLI parser (rejects unknown flags or missing values so `--dry-run` can never be bypassed).
 *   - `--ollama` defaults to loopback only (requires `--allow-remote-ollama` for non-loopback hosts).
 *   - `--submit` requires HTTPS on `equinox.outfight.studio` (or `--allow-custom-submit` for other HTTPS hosts), with `redirect: 'error'`.
 */
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const OUT_DIR = path.join(__dirname, 'out');
const EQUINOX_VERSION = '5.15.0';
const MODEL_TAG_RE = /^[A-Za-z0-9._:/-]{2,72}$/;
const DEFAULT_ALLOWED_SUBMIT_HOSTS = new Set(['equinox.outfight.studio']);

function isLoopbackHost(hostname) {
  const h = String(hostname || '').toLowerCase();
  return h === '127.0.0.1' || h === 'localhost' || h === '::1' || h === '[::1]';
}

function parseArgs(argv) {
  const opts = {
    model: 'rnj-1:latest',
    role: 'coder',
    ollamaUrl: process.env.OLLAMA_HOST || 'http://127.0.0.1:11434',
    submitUrl: '',
    dryRun: false,
    allowRemoteOllama: false,
    allowCustomSubmit: false,
    outDir: OUT_DIR,
    notes: '',
  };

  const valueFlags = new Set(['--model', '--role', '--ollama', '--submit', '--notes', '--out']);
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (valueFlags.has(a)) {
      const val = argv[i + 1];
      if (!val || val.startsWith('--')) {
        console.error(`Missing or malformed value for ${a}`);
        process.exit(2);
      }
      if (a === '--model') opts.model = val;
      else if (a === '--role') opts.role = val;
      else if (a === '--ollama') opts.ollamaUrl = val;
      else if (a === '--submit') opts.submitUrl = val;
      else if (a === '--notes') opts.notes = val;
      else if (a === '--out') opts.outDir = val;
      i += 1;
    } else if (a === '--dry-run') {
      opts.dryRun = true;
    } else if (a === '--allow-remote-ollama') {
      opts.allowRemoteOllama = true;
    } else if (a === '--allow-custom-submit') {
      opts.allowCustomSubmit = true;
    } else {
      console.error(`Unknown argument: ${a}`);
      process.exit(2);
    }
  }

  if (!MODEL_TAG_RE.test(opts.model)) {
    console.error(`Invalid --model tag "${opts.model}"`);
    process.exit(2);
  }
  if (!['coder', 'compressor', 'dual'].includes(opts.role)) {
    console.error(`Invalid --role "${opts.role}" (expected coder, compressor, or dual)`);
    process.exit(2);
  }

  // Validate Ollama URL (loopback required unless explicitly opted in)
  let ollamaParsed;
  try {
    ollamaParsed = new URL(opts.ollamaUrl);
  } catch {
    console.error(`Invalid --ollama URL: ${opts.ollamaUrl}`);
    process.exit(2);
  }
  if (!['http:', 'https:'].includes(ollamaParsed.protocol)) {
    console.error('--ollama URL must use http:// or https://');
    process.exit(2);
  }
  if (!opts.allowRemoteOllama && !isLoopbackHost(ollamaParsed.hostname)) {
    console.error(
      `Refusing non-loopback Ollama host "${ollamaParsed.hostname}". Pass --allow-remote-ollama if intentional.`
    );
    process.exit(2);
  }
  opts.ollamaUrl = ollamaParsed.origin;

  // Validate --submit URL (HTTPS allowlist by default; never silently post to internal endpoints)
  if (opts.submitUrl) {
    let subParsed;
    try {
      subParsed = new URL(opts.submitUrl);
    } catch {
      console.error(`Invalid --submit URL: ${opts.submitUrl}`);
      process.exit(2);
    }
    const allowedDefault =
      subParsed.protocol === 'https:' && DEFAULT_ALLOWED_SUBMIT_HOSTS.has(subParsed.hostname.toLowerCase());
    const allowedLocalDev = opts.allowCustomSubmit && subParsed.protocol === 'http:' && isLoopbackHost(subParsed.hostname);
    const allowedCustomHttps = opts.allowCustomSubmit && subParsed.protocol === 'https:';
    if (!allowedDefault && !allowedLocalDev && !allowedCustomHttps) {
      console.error(
        `Refusing --submit destination "${opts.submitUrl}". Default allowed host is https://equinox.outfight.studio (or pass --allow-custom-submit).`
      );
      process.exit(2);
    }
  }

  return opts;
}

function detectHardware() {
  let gpuName = 'Local GPU';
  let vramGb = null;
  let memoryKind = 'VRAM';

  try {
    const out = execFileSync(
      'nvidia-smi',
      ['--query-gpu=name,memory.total', '--format=csv,noheader,nounits'],
      { encoding: 'utf8', timeout: 4000, stdio: ['ignore', 'pipe', 'ignore'] }
    ).trim();
    const first = out.split(/\r?\n/)[0] || '';
    const [name, memMb] = first.split(',').map((s) => s.trim());
    if (name) gpuName = name;
    if (memMb && Number.isFinite(Number(memMb))) {
      vramGb = Math.max(2, Math.round(Number(memMb) / 1024));
    }
  } catch {
    if (process.platform === 'darwin') {
      gpuName = `Apple Silicon (${os.arch()})`;
      vramGb = Math.max(8, Math.round(os.totalmem() / 1024 ** 3));
      memoryKind = 'Unified RAM';
    } else {
      gpuName = `${os.cpus()[0]?.model?.slice(0, 48) || 'CPU / Integrated GPU'}`;
      vramGb = Math.max(4, Math.round(os.totalmem() / 1024 ** 3));
      memoryKind = 'System RAM';
    }
  }

  const osLabel =
    process.platform === 'win32'
      ? 'Windows 11'
      : process.platform === 'darwin'
        ? `macOS (${os.arch()})`
        : `Linux (${os.arch()})`;

  return { gpuName: gpuName.slice(0, 70), vramGb: vramGb || 16, memoryKind, osLabel };
}

function stripFences(raw) {
  const trimmed = String(raw || '').trim();
  const match = /```(?:json)?\s*([\s\S]*?)```/i.exec(trimmed);
  return (match ? match[1] : trimmed).trim();
}

async function ollamaChat(ollamaUrl, model, prompt) {
  const started = Date.now();
  const resp = await fetch(`${ollamaUrl}/api/chat`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    redirect: 'error',
    signal: AbortSignal.timeout(90_000),
    body: JSON.stringify({
      model,
      stream: false,
      format: 'json',
      options: { temperature: 0.1, num_predict: 384 },
      messages: [
        {
          role: 'system',
          content: 'Return ONLY valid strict JSON matching the exact schema requested. Zero explanation or markdown prose.',
        },
        { role: 'user', content: prompt },
      ],
    }),
  });
  const elapsedMs = Date.now() - started;
  if (!resp.ok) {
    throw new Error(`Ollama /api/chat failed (${resp.status}): ${(await resp.text()).slice(0, 200)}`);
  }
  const data = await resp.json();
  const evalCount = Number(data.eval_count || 0);
  const evalDurNs = Number(data.eval_duration || 0);
  const tokPerSec = evalCount > 0 && evalDurNs > 0 ? evalCount / (evalDurNs / 1e9) : null;
  return {
    content: data.message?.content || '',
    elapsedMs,
    tokPerSec,
  };
}

async function detectModelVramGb(ollamaUrl, model) {
  try {
    const resp = await fetch(`${ollamaUrl}/api/ps`, { redirect: 'error', signal: AbortSignal.timeout(4000) });
    if (!resp.ok) return null;
    const data = await resp.json();
    const hit = (data.models || []).find(
      (m) => m.name === model || m.model === model || String(m.name || '').startsWith(`${model.split(':')[0]}:`)
    );
    const bytes = Number(hit?.size_vram || hit?.size || 0);
    if (bytes > 0) return Number((bytes / 1024 ** 3).toFixed(1));
  } catch {
    // Unknown telemetry
  }
  return null;
}

/**
 * Task 1 (ZERO code execution): verifies surgical `replace_lines` JSON contract on a real off-by-one bug.
 * Source snippet given to model:
 *   1: export function clampSeats(n) {
 *   2:   const v = Math.trunc(Number(n));
 *   3:   if (!Number.isInteger(v) || v < 0) return 1;
 *   4:   if (v > 500) return 500;
 *   5:   return v;
 *   6: }
 * Bug on line 3: `v < 0` allows `0` seats! Fix MUST target line 3 (start_line=3, end_line=3)
 * and replace it so `v < 1` or `v <= 0` returns `1` while preserving `!Number.isInteger(v)`.
 */
function verifyTask1LineEditJson(rawOutput) {
  const parsed = JSON.parse(stripFences(rawOutput));
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
    return { passed: false, reason: 'Output is not a JSON object' };
  }
  const keys = Object.keys(parsed).sort();
  if (JSON.stringify(keys) !== JSON.stringify(['end_line', 'new_text', 'start_line'])) {
    return { passed: false, reason: `Unexpected JSON keys: ${keys.join(',')}` };
  }
  if (parsed.start_line !== 3 || parsed.end_line !== 3) {
    return { passed: false, reason: `Expected start_line=3, end_line=3; got ${parsed.start_line}..${parsed.end_line}` };
  }
  const line = String(parsed.new_text || '').trim();
  const fixesZero = /v\s*<\s*1|v\s*<=\s*0/.test(line);
  const preservesCheck = /!Number\.isInteger\(\s*v\s*\)/.test(line) && /return\s+1\s*;?/.test(line);
  if (!fixesZero || !preservesCheck || line.includes('\n')) {
    return { passed: false, reason: `Replacement line did not cleanly fix bug on line 3: ${line.slice(0, 120)}` };
  }
  return { passed: true, reason: 'Exact 1-line surgical replace_lines JSON contract passed (zero code execution)' };
}

/**
 * Task 2 (ZERO code execution): strict deep structural equality on MCP JSON config refactor.
 */
function verifyTask2McpJson(rawOutput) {
  const parsed = JSON.parse(stripFences(rawOutput));
  const expected = {
    mcpServers: {
      existing: { command: 'node', args: ['index.js'] },
      equinox: { command: 'equinox', args: ['mcp'] },
    },
  };
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
    return { passed: false, reason: 'Root is not a JSON object' };
  }
  if (JSON.stringify(Object.keys(parsed)) !== JSON.stringify(['mcpServers'])) {
    return { passed: false, reason: 'Unexpected top-level keys' };
  }
  const servers = parsed.mcpServers;
  if (!servers || typeof servers !== 'object' || Array.isArray(servers)) {
    return { passed: false, reason: 'mcpServers is not an object' };
  }
  if (JSON.stringify(Object.keys(servers).sort()) !== JSON.stringify(['equinox', 'existing'])) {
    return { passed: false, reason: `Expected exact servers [equinox, existing], got [${Object.keys(servers).join(',')}]` };
  }
  const eqDeep = (a, b) => JSON.stringify(a) === JSON.stringify(b);
  const normServer = (s) => ({ command: s?.command, args: s?.args, extraKeys: Object.keys(s || {}).filter((k) => k !== 'command' && k !== 'args') });
  const eNorm = normServer(servers.existing);
  const qNorm = normServer(servers.equinox);
  if (eNorm.extraKeys.length > 0 || qNorm.extraKeys.length > 0) {
    return { passed: false, reason: 'Unexpected extra keys in server definitions' };
  }
  if (!eqDeep({ command: eNorm.command, args: eNorm.args }, expected.mcpServers.existing)) {
    return { passed: false, reason: 'Existing MCP server was altered' };
  }
  if (!eqDeep({ command: qNorm.command, args: qNorm.args }, expected.mcpServers.equinox)) {
    return { passed: false, reason: 'Equinox MCP server entry does not match exact schema' };
  }
  return { passed: true, reason: 'Exact deep structural MCP config JSON verified' };
}

function escapeXml(str) {
  return String(str)
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;');
}

function buildSvgCard(result, memoryKind) {
  const passColor = result.edit_pass_rate >= 80 ? '#34d399' : result.edit_pass_rate >= 50 ? '#fbbf24' : '#f87171';
  const speedText = result.tok_per_sec_measured ? result.tok_per_sec.toFixed(1) : 'N/A';
  const vramText = result.vram_measured ? `${result.vram_used_gb.toFixed(1)} GB` : 'N/A';

  return `<svg xmlns="http://www.w3.org/2000/svg" width="1200" height="630" viewBox="0 0 1200 630" fill="none">
  <defs>
    <linearGradient id="bg" x1="0" y1="0" x2="1200" y2="630" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#0b0d12"/>
      <stop offset="55%" stop-color="#111520"/>
      <stop offset="100%" stop-color="#0a0c10"/>
    </linearGradient>
    <linearGradient id="accent" x1="0" y1="0" x2="1" y2="0">
      <stop offset="0%" stop-color="#fbbf24"/>
      <stop offset="100%" stop-color="#34d399"/>
    </linearGradient>
  </defs>
  <rect width="1200" height="630" fill="url(#bg)"/>
  <rect x="34" y="34" width="1132" height="562" rx="28" fill="#121621" stroke="rgba(255,255,255,0.14)" stroke-width="2"/>

  <circle cx="96" cy="96" r="22" stroke="#f59e0b" stroke-width="2.5"/>
  <path d="M96 74 A22 22 0 0 0 96 118 Z" fill="#f3f1eb"/>
  <text x="134" y="105" font-family="Segoe UI, Arial, sans-serif" font-size="30" font-weight="800" fill="#f3f1eb">EQUINOX</text>
  <rect x="292" y="76" width="248" height="36" rx="18" fill="rgba(245,158,11,0.14)" stroke="rgba(245,158,11,0.4)"/>
  <text x="416" y="100" text-anchor="middle" font-family="Consolas, monospace" font-size="16" font-weight="700" fill="#fbbf24">LOCAL GPU BENCHMARK</text>
  <text x="1120" y="102" text-anchor="end" font-family="Consolas, monospace" font-size="18" fill="#9ba1ad">equinox.outfight.studio</text>

  <text x="74" y="206" font-family="Consolas, monospace" font-size="22" fill="#9ba1ad">${escapeXml(result.gpu_name)} · ${result.vram_gb} GB ${escapeXml(memoryKind)} · ${escapeXml(result.os)}</text>
  <text x="74" y="276" font-family="Segoe UI, Arial, sans-serif" font-size="56" font-weight="800" fill="#f3f1eb">${escapeXml(result.model_tag)}</text>
  <rect x="74" y="302" width="1052" height="4" rx="2" fill="url(#accent)" opacity="0.75"/>

  <g transform="translate(74, 342)">
    <rect width="246" height="156" rx="18" fill="#0b0d12" stroke="rgba(255,255,255,0.1)"/>
    <text x="24" y="42" font-family="Consolas, monospace" font-size="15" fill="#9ba1ad">VERIFIED EDIT PASS</text>
    <text x="24" y="102" font-family="Segoe UI, Arial, sans-serif" font-size="52" font-weight="800" fill="${passColor}">${result.edit_pass_rate.toFixed(0)}%</text>
    <text x="24" y="136" font-family="Consolas, monospace" font-size="16" fill="#9ba1ad">${result.edit_tasks_passed}/${result.edit_tasks_total} pure-data checks</text>
  </g>

  <g transform="translate(342, 342)">
    <rect width="246" height="156" rx="18" fill="#0b0d12" stroke="rgba(255,255,255,0.1)"/>
    <text x="24" y="42" font-family="Consolas, monospace" font-size="15" fill="#9ba1ad">THROUGHPUT</text>
    <text x="24" y="102" font-family="Segoe UI, Arial, sans-serif" font-size="48" font-weight="800" fill="#fbbf24">${speedText}</text>
    <text x="24" y="136" font-family="Consolas, monospace" font-size="16" fill="#9ba1ad">tokens / sec ($0 API)</text>
  </g>

  <g transform="translate(610, 342)">
    <rect width="246" height="156" rx="18" fill="#0b0d12" stroke="rgba(255,255,255,0.1)"/>
    <text x="24" y="42" font-family="Consolas, monospace" font-size="15" fill="#9ba1ad">AVG LATENCY</text>
    <text x="24" y="102" font-family="Segoe UI, Arial, sans-serif" font-size="48" font-weight="800" fill="#f3f1eb">${(result.latency_ms / 1000).toFixed(1)}s</text>
    <text x="24" y="136" font-family="Consolas, monospace" font-size="16" fill="#9ba1ad">per atomic slice</text>
  </g>

  <g transform="translate(878, 342)">
    <rect width="246" height="156" rx="18" fill="#0b0d12" stroke="rgba(255,255,255,0.1)"/>
    <text x="24" y="42" font-family="Consolas, monospace" font-size="15" fill="#9ba1ad">VRAM FOOTPRINT</text>
    <text x="24" y="102" font-family="Segoe UI, Arial, sans-serif" font-size="48" font-weight="800" fill="#38bdf8">${vramText}</text>
    <text x="24" y="136" font-family="Consolas, monospace" font-size="16" fill="#9ba1ad">role: ${escapeXml(result.role)}</text>
  </g>

  <text x="74" y="556" font-family="Consolas, monospace" font-size="16" fill="#6f7684">Equinox v${escapeXml(result.equinox_version)} · MIT Source · Run yours: node scripts/gtm/benchmark-card.mjs</text>
</svg>`;
}

function findHeadlessBrowser() {
  const candidates = [
    'C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe',
    'C:\\Program Files\\Microsoft\\Edge\\Application\\msedge.exe',
    'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
    '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
    '/usr/bin/google-chrome',
    '/usr/bin/chromium',
    '/usr/bin/chromium-browser',
  ];
  return candidates.find((c) => fs.existsSync(c)) || null;
}

function tryRenderPngFromSvg(svgPath, pngPath) {
  const browser = findHeadlessBrowser();
  if (!browser) return false;

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'eqx-card-'));
  const htmlPath = path.join(tmpDir, 'card.html');
  const svgContent = fs.readFileSync(svgPath, 'utf8');
  fs.writeFileSync(
    htmlPath,
    `<!doctype html><html><body style="margin:0;background:#0b0d12;overflow:hidden;">${svgContent}</body></html>`,
    'utf8'
  );
  try {
    if (fs.existsSync(pngPath)) fs.unlinkSync(pngPath);
    const fileUrl = pathToFileURL(htmlPath).href;
    execFileSync(
      browser,
      [
        '--headless=new',
        '--disable-gpu',
        '--hide-scrollbars',
        '--no-first-run',
        '--window-size=1200,630',
        `--screenshot=${pngPath}`,
        fileUrl,
      ],
      { timeout: 20_000, stdio: 'ignore' }
    );
    return fs.existsSync(pngPath) && fs.statSync(pngPath).size > 1000;
  } catch {
    return false;
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  fs.mkdirSync(opts.outDir, { recursive: true });
  const hw = detectHardware();

  const task1Prompt = `Given this numbered JavaScript function with a bug on line 3 (it allows 0 seats when minimum must be 1):
1: export function clampSeats(n) {
2:   const v = Math.trunc(Number(n));
3:   if (!Number.isInteger(v) || v < 0) return 1;
4:   if (v > 500) return 500;
5:   return v;
6: }

Return STRICT JSON with exact keys {"start_line": 3, "end_line": 3, "new_text": "<fixed line 3>"} so 0 or negative seats return 1 while keeping !Number.isInteger(v).`;

  const task2Prompt = `Update this JSON config by preserving "existing" untouched (exact command and args) and adding "equinox": {"command": "equinox", "args": ["mcp"]} inside "mcpServers". Return STRICT JSON with no extra keys:
{"mcpServers":{"existing":{"command":"node","args":["index.js"]}}}`;

  console.log(
    `Running Equinox 2-task pure-data GPU benchmark on ${opts.model} (${hw.gpuName}, ${hw.vramGb} GB ${hw.memoryKind})...`
  );

  const r1 = await ollamaChat(opts.ollamaUrl, opts.model, task1Prompt);
  let t1 = { passed: false, reason: 'JSON parse error' };
  try {
    t1 = verifyTask1LineEditJson(r1.content);
  } catch (err) {
    t1 = { passed: false, reason: err.message };
  }

  const r2 = await ollamaChat(opts.ollamaUrl, opts.model, task2Prompt);
  let t2 = { passed: false, reason: 'JSON parse error' };
  try {
    t2 = verifyTask2McpJson(r2.content);
  } catch (err) {
    t2 = { passed: false, reason: err.message };
  }

  const passed = (t1.passed ? 1 : 0) + (t2.passed ? 1 : 0);
  const total = 2;
  const speeds = [r1.tokPerSec, r2.tokPerSec].filter((v) => typeof v === 'number' && Number.isFinite(v) && v > 0);
  const tokPerSecMeasured = speeds.length > 0;
  const avgTokPerSec = tokPerSecMeasured
    ? Number((speeds.reduce((a, b) => a + b, 0) / speeds.length).toFixed(1))
    : null;
  const avgLatencyMs = Math.max(50, Math.round((r1.elapsedMs + r2.elapsedMs) / 2));
  const measuredVramGb = await detectModelVramGb(opts.ollamaUrl, opts.model);

  const resultRecord = {
    gpu_name: hw.gpuName,
    vram_gb: hw.vramGb,
    os: hw.osLabel,
    model_tag: opts.model,
    role: opts.role,
    edit_tasks_passed: passed,
    edit_tasks_total: total,
    edit_pass_rate: Number(((passed / total) * 100).toFixed(1)),
    tok_per_sec: avgTokPerSec,
    tok_per_sec_measured: tokPerSecMeasured,
    latency_ms: avgLatencyMs,
    vram_used_gb: measuredVramGb,
    vram_measured: measuredVramGb !== null,
    equinox_version: EQUINOX_VERSION,
    notes:
      opts.notes ||
      `Automated 2-task pure-data benchmark (replace_lines=${t1.passed ? 'pass' : 'fail'}, mcp_json=${t2.passed ? 'pass' : 'fail'})`,
  };

  const jsonPath = path.join(opts.outDir, 'benchmark-result.json');
  const svgPath = path.join(opts.outDir, 'benchmark-card.svg');
  const pngPath = path.join(opts.outDir, 'benchmark-card.png');

  fs.writeFileSync(
    jsonPath,
    JSON.stringify({ ...resultRecord, task_details: { task1: t1, task2: t2 } }, null, 2),
    'utf8'
  );
  fs.writeFileSync(svgPath, buildSvgCard(resultRecord, hw.memoryKind), 'utf8');
  const pngOk = tryRenderPngFromSvg(svgPath, pngPath);

  console.log(
    `BENCHMARK_CARD_OK: pass=${passed}/${total} (${resultRecord.edit_pass_rate}%) | speed=${tokPerSecMeasured ? `${avgTokPerSec} tok/s` : 'unknown'} | latency=${avgLatencyMs}ms | vram=${measuredVramGb !== null ? `${measuredVramGb}GB` : 'unknown'}`
  );
  console.log(`Artifacts: ${jsonPath} | ${svgPath}${pngOk ? ` | ${pngPath}` : ''}`);

  if (opts.submitUrl) {
    if (!tokPerSecMeasured || measuredVramGb === null) {
      console.error('Cannot submit benchmark: Ollama did not report measured tok/s or VRAM footprint.');
      process.exit(1);
    }
    const submitPayload = {
      gpu_name: resultRecord.gpu_name,
      vram_gb: resultRecord.vram_gb,
      os: resultRecord.os,
      model_tag: resultRecord.model_tag,
      role: resultRecord.role,
      edit_tasks_passed: resultRecord.edit_tasks_passed,
      edit_tasks_total: resultRecord.edit_tasks_total,
      tok_per_sec: resultRecord.tok_per_sec,
      latency_ms: resultRecord.latency_ms,
      vram_used_gb: resultRecord.vram_used_gb,
      equinox_version: resultRecord.equinox_version,
      notes: resultRecord.notes,
    };
    if (opts.dryRun) {
      console.log('DRY_RUN submission payload (nothing sent):', JSON.stringify(submitPayload, null, 2));
      return;
    }
    const resp = await fetch(opts.submitUrl, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      redirect: 'error',
      signal: AbortSignal.timeout(15_000),
      body: JSON.stringify(submitPayload),
    });
    const text = await resp.text();
    if (!resp.ok) {
      console.error(`Submit failed (${resp.status}): ${text}`);
      process.exit(1);
    }
    console.log(`LEADERBOARD_SUBMIT_OK (${resp.status}): ${text}`);
  }
}

main().catch((err) => {
  console.error('benchmark-card error:', err.message);
  process.exit(1);
});
