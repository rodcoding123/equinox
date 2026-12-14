export interface GpuInfo {
  name: string;
  vram_total_mb: number;
  vram_used_mb: number;
  vram_free_mb: number;
  utilization_pct: number;
}

export interface HardwareProfile {
  os: string;
  arch: string;
  cpu_brand: string;
  cpu_cores: number;
  ram_total_mb: number;
  ram_available_mb: number;
  equinox_rss_mb: number;
  gpu: GpuInfo | null;
  recommended_quant: string;
  recommended_note: string;
}

export interface DiscoveredBackend {
  name: string;
  endpoint: string;
  online: boolean;
  models: string[];
  latency_ms: number;
}

export interface EngineRuntimeStatus {
  status: string;
  mode: string;
  active_endpoint: string;
  active_model: string;
  managed_pid: number | null;
  idle_seconds: number | null;
  idle_unload_secs: number;
  ple_configured: boolean;
  discovered_backends: DiscoveredBackend[];
  last_error: string | null;
}

export interface ProviderStatus {
  id: string;
  label: string;
  kind: string;
  installed: boolean;
  binary_path: string | null;
  version: string | null;
  mcp_capable: boolean;
}

export interface MeridianStats {
  total_work_orders: number;
  local_succeeded: number;
  escalated_count: number;
  total_task_runs: number;
  t0_t1_runs: number;
  t2_t3_runs: number;
  local_tokens_used: number;
  frontier_tokens_saved: number;
  memory_count: number;
  active_tasks: number;
  local_offload_ratio: number;
}

export interface TransitEvent {
  id: number;
  kind: string;
  provider: string;
  title: string;
  detail: string;
  tokens_local: number;
  tokens_saved: number;
  created_at: string;
}

export interface MemoryItem {
  id: string;
  kind: string;
  scope: string;
  title: string;
  content: string;
  source_provider: string;
  tags: string[];
  pinned: boolean;
  created_at: string;
  updated_at: string;
}

export interface WorkOrder {
  id: string;
  title: string;
  spec: string;
  repo_path: string;
  files_hint: string[];
  verify_cmd: string | null;
  use_worktree: boolean;
  worktree_path: string | null;
  branch_name: string | null;
  requested_by: string;
  assigned_engine: string;
  escalate_to: string | null;
  status: string;
  max_steps: number;
  steps_taken: number;
  local_tokens_in: number;
  local_tokens_out: number;
  frontier_tokens_saved: number;
  verify_passed: boolean | null;
  verify_output: string | null;
  git_diff: string | null;
  summary: string | null;
  error: string | null;
  created_at: string;
  started_at: string | null;
  finished_at: string | null;
}

export interface WorkOrderStep {
  id: number;
  work_order_id: string;
  step_no: number;
  actor: string;
  tool_name: string | null;
  input_summary: string;
  output_summary: string;
  duration_ms: number;
  created_at: string;
}

export interface ScheduledTask {
  id: string;
  name: string;
  description: string;
  source: string;
  source_path: string | null;
  tier: string;
  provider: string;
  escalate_provider: string | null;
  schedule: string;
  rrule_raw: string | null;
  enabled: boolean;
  notify_policy: string;
  command: string | null;
  prompt: string | null;
  repo_path: string | null;
  last_run_at: string | null;
  last_status: string | null;
  created_at: string;
  updated_at: string;
}

export interface TaskRun {
  id: string;
  task_id: string;
  tier_used: string;
  provider_used: string;
  status: string;
  escalated: boolean;
  silent: boolean;
  output: string;
  local_tokens: number;
  frontier_tokens_saved: number;
  duration_ms: number;
  started_at: string;
  finished_at: string | null;
}

export interface LocalEngineConfig {
  mode: string;
  endpoint: string;
  model: string;
  api_key: string | null;
  idle_unload_secs: number;
  llama_server_bin: string | null;
  model_path: string | null;
  ple_path: string | null;
  ctx_size: number;
  gpu_layers: number;
  kv_cache_type: string;
  spec_mtp: boolean;
  lazy_mode: string;
  extra_args: string[];
}

export interface McpSetupSnippets {
  http_endpoint: string;
  claude_cli_http: string;
  claude_cli_stdio: string;
  codex_toml: string;
  gemini_json: string;
}

export interface Qwen4BootstrapPlan {
  repo_id: string;
  base_ple_repo: string;
  recommended_quant: string;
  hardware_summary: string;
  ple_warning: string;
  download_commands: string[];
  llama_server_command: string;
  equinox_config_snippet: string;
}

export interface InstallJobState {
  state: string;
  percent: number;
  step: string;
  message: string;
}

export interface ChatMessage {
  id: number;
  role: 'user' | 'assistant' | string;
  mode_requested: string;
  provider_used: string;
  route_reason: string;
  content: string;
  local_tokens: number;
  frontier_tokens_saved: number;
  created_at: string;
}

export interface SetupStatus {
  claude_installed: boolean;
  claude_connected: boolean;
  codex_installed: boolean;
  codex_connected: boolean;
  gemini_available: boolean;
  gemini_connected: boolean;
  protocols_synced: boolean;
  offload_mode: 'balanced' | 'maximum' | string;
  offload_skill_installed: boolean;
  enforce_hooks: boolean;
  hooks_installed: boolean;
  hooks_providers: string[];
  autostart_enabled: boolean;
  ollama_installed: boolean;
  ollama_models: string[];
  lmstudio_installed: boolean;
  llama_server_installed: boolean;
  local_ready: boolean;
  active_local_model: string;
  active_local_endpoint: string;
  install_job: InstallJobState;
}

export interface BenchmarkScore {
  label: string;
  benchmark: string;
  score: number;
  display: string;
}

export interface ModelRecommendation {
  id: string;
  name: string;
  tagline: string;
  reason: string;
  install_method: string;
  source_ref: string;
  size_gb: number;
  speed_hint: string;
  highlights: string[];
  benchmarks: BenchmarkScore[];
  fit: 'ideal' | 'good' | 'tight' | 'too_heavy' | string;
  fit_label: string;
  recommended: boolean;
  already_installed: boolean;
  active: boolean;
}

export interface CatalogResponse {
  use_case: string;
  hardware_tier_label: string;
  effective_vram_gb: number;
  ram_gb: number;
  models: ModelRecommendation[];
}

export interface QueueStatus {
  max_concurrent: number;
  min_free_ram_mb: number;
  running_count: number;
  queued_count: number;
  running_ids: string[];
  queued_ids: string[];
  ram_free_mb: number;
  ram_total_mb: number;
  vram_free_mb: number | null;
  vram_total_mb: number | null;
  engine_loaded: boolean;
  pressure: 'smooth' | 'busy' | 'tight' | 'protected' | string;
  summary_pt: string;
}

export interface ProviderUsageMetric {
  provider: string;
  label: string;
  sessions_count: number;
  active_now_count: number;
  top_model: string | null;
  input_tokens: number;
  cache_write_tokens: number;
  cache_read_tokens: number;
  output_tokens: number;
  billable_tokens: number;
  total_tokens: number;
  tokens_saved: number;
  work_orders_offloaded: number;
  mcp_context_calls: number;
  savings_pct: number;
}

export interface ProviderMetricsReport {
  window_days: number;
  updated_at: string;
  total_billable_tokens: number;
  total_cache_tokens: number;
  total_local_tokens: number;
  total_tokens_saved: number;
  overall_savings_pct: number;
  providers: ProviderUsageMetric[];
}

export interface LiveSession {
  id: string;
  provider: 'claude' | 'codex' | 'gemini' | string;
  session_id: string;
  source_path: string;
  project: string;
  repo_path: string | null;
  is_worktree: boolean;
  git_branch: string | null;
  git_head: string | null;
  dirty_files_count: number;
  dirty_files_preview: string[];
  title: string;
  recent_user_goal: string;
  last_summary: string;
  model: string | null;
  billable_tokens: number;
  output_tokens: number;
  cache_tokens: number;
  last_active_at: string;
  is_active_now: boolean;
}

export interface SessionHandoff {
  id: string;
  source_provider: string;
  source_session_id: string | null;
  target_provider: string;
  project: string;
  repo_path: string;
  worktree_path: string | null;
  git_branch: string | null;
  git_head: string | null;
  title: string;
  objective: string;
  completed_summary: string;
  pending_next_steps: string;
  touched_files: string[];
  git_diff_stat: string | null;
  resume_prompt: string;
  status: 'ready' | 'claimed' | 'completed' | string;
  claimed_by: string | null;
  created_at: string;
  updated_at: string;
}

export interface OverviewPayload {
  hardware: HardwareProfile;
  stats: MeridianStats;
  engine: EngineRuntimeStatus;
  queue?: QueueStatus;
  providers: ProviderStatus[];
  recent_events: TransitEvent[];
  recent_work_orders: WorkOrder[];
  tasks: ScheduledTask[];
  server_url: string;
}

export interface ProvidersPayload {
  providers: ProviderStatus[];
  engine: EngineRuntimeStatus;
  hardware: HardwareProfile;
  local_engine_config: LocalEngineConfig;
  mcp_snippets: McpSetupSnippets;
  qwen4_bootstrap: Qwen4BootstrapPlan;
}

async function req<T>(path: string, init?: RequestInit): Promise<T> {
  const resp = await fetch(path, {
    headers: { 'Content-Type': 'application/json', ...(init?.headers ?? {}) },
    ...init,
  });
  const text = await resp.text();
  let data: unknown = {};
  try {
    data = text ? JSON.parse(text) : {};
  } catch {
    data = { error: text };
  }
  if (!resp.ok) {
    const errMsg =
      typeof data === 'object' && data !== null && 'error' in data
        ? String((data as { error: unknown }).error)
        : `HTTP ${resp.status}`;
    throw new Error(errMsg);
  }
  return data as T;
}

export const api = {
  overview: () => req<OverviewPayload>('/api/overview'),
  brainList: (params?: { q?: string; scope?: string; kind?: string }) => {
    const qs = new URLSearchParams();
    if (params?.q) qs.set('q', params.q);
    if (params?.scope) qs.set('scope', params.scope);
    if (params?.kind) qs.set('kind', params.kind);
    return req<{ items: MemoryItem[] }>(`/api/brain?${qs.toString()}`);
  },
  brainCreate: (body: {
    kind: string;
    scope: string;
    title: string;
    content: string;
    source_provider: string;
    tags: string[];
    pinned: boolean;
  }) => req<MemoryItem>('/api/brain', { method: 'POST', body: JSON.stringify(body) }),
  brainPin: (id: string, pinned: boolean) =>
    req<{ ok: boolean }>(`/api/brain/${id}/pin`, {
      method: 'PATCH',
      body: JSON.stringify({ pinned }),
    }),
  brainDelete: (id: string) => req<{ ok: boolean }>(`/api/brain/${id}`, { method: 'DELETE' }),
  brainDigest: (scope?: string, caller?: string) => {
    const qs = new URLSearchParams();
    if (scope) qs.set('scope', scope);
    if (caller) qs.set('caller', caller);
    return req<{ markdown: string; approx_tokens: number; included_memories: number }>(
      `/api/brain/digest?${qs.toString()}`
    );
  },
  brainConsolidate: () =>
    req<{ created: MemoryItem[]; local_tokens: number }>('/api/brain/consolidate', {
      method: 'POST',
      body: '{}',
    }),
  brainScanRepos: (root_path: string) =>
    req<{ scanned: number; projects: MemoryItem[] }>('/api/brain/scan-repos', {
      method: 'POST',
      body: JSON.stringify({ root_path }),
    }),
  chatList: () => req<{ messages: ChatMessage[] }>('/api/chat'),
  chatSend: (body: { mode: string; prompt: string; scope?: string }) =>
    req<{ user_message: ChatMessage; assistant_message: ChatMessage }>('/api/chat', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  chatClear: () => req<{ ok: boolean }>('/api/chat', { method: 'DELETE' }),
  workOrdersList: () => req<{ items: WorkOrder[] }>('/api/work-orders'),
  workOrderGet: (id: string) =>
    req<{ work_order: WorkOrder; steps: WorkOrderStep[] }>(`/api/work-orders/${id}`),
  workOrderDispatch: (body: {
    title: string;
    spec: string;
    repo_path: string;
    files_hint: string[];
    verify_cmd?: string;
    use_worktree: boolean;
    requested_by: string;
    max_steps?: number;
  }) => req<WorkOrder>('/api/work-orders', { method: 'POST', body: JSON.stringify(body) }),
  workOrderApply: (id: string) =>
    req<WorkOrder>(`/api/work-orders/${id}/apply`, { method: 'POST', body: '{}' }),
  workOrderEscalate: (id: string, provider: string) =>
    req<WorkOrder>(`/api/work-orders/${id}/escalate`, {
      method: 'POST',
      body: JSON.stringify({ provider }),
    }),
  tasksList: () => req<{ tasks: ScheduledTask[]; runs: TaskRun[] }>('/api/tasks'),
  taskCreate: (body: {
    name: string;
    description: string;
    tier: string;
    provider: string;
    escalate_provider?: string;
    schedule: string;
    enabled: boolean;
    notify_policy: string;
    command?: string;
    prompt?: string;
    repo_path?: string;
  }) => req<ScheduledTask>('/api/tasks', { method: 'POST', body: JSON.stringify(body) }),
  tasksImport: () =>
    req<{ imported: number; tasks: ScheduledTask[] }>('/api/tasks/import', {
      method: 'POST',
      body: '{}',
    }),
  taskToggle: (id: string, enabled: boolean) =>
    req<{ ok: boolean }>(`/api/tasks/${id}/toggle`, {
      method: 'PATCH',
      body: JSON.stringify({ enabled }),
    }),
  taskUpdateTier: (id: string, tier: string, provider: string, escalate_provider?: string) =>
    req<{ ok: boolean }>(`/api/tasks/${id}/tier`, {
      method: 'PATCH',
      body: JSON.stringify({ tier, provider, escalate_provider: escalate_provider || null }),
    }),
  taskUpdate: (
    id: string,
    body: {
      name: string;
      schedule: string;
      notify_policy: string;
      tier: string;
      provider: string;
      escalate_provider?: string;
      command?: string;
      prompt?: string;
      repo_path?: string;
    }
  ) => req<{ ok: boolean }>(`/api/tasks/${id}`, { method: 'PUT', body: JSON.stringify(body) }),
  setupProtocols: (enabled: boolean) =>
    req<{ ok: boolean; message: string }>('/api/setup/protocols', {
      method: 'POST',
      body: JSON.stringify({ enabled }),
    }),
  setupOffloadMode: (mode: 'balanced' | 'maximum') =>
    req<{ ok: boolean; mode: string; message: string }>('/api/setup/offload-mode', {
      method: 'POST',
      body: JSON.stringify({ mode }),
    }),
  setupHooks: (enabled: boolean) =>
    req<{
      ok: boolean;
      enabled: boolean;
      hooks_installed: boolean;
      hooks_providers: string[];
      message: string;
    }>('/api/setup/hooks', {
      method: 'POST',
      body: JSON.stringify({ enabled }),
    }),
  setupAutostart: (enabled: boolean) =>
    req<{ ok: boolean; message: string }>('/api/setup/autostart', {
      method: 'POST',
      body: JSON.stringify({ enabled }),
    }),
  setupShortcut: () =>
    req<{ ok: boolean; message: string }>('/api/setup/shortcut', {
      method: 'POST',
      body: '{}',
    }),
  taskDelete: (id: string) => req<{ ok: boolean }>(`/api/tasks/${id}`, { method: 'DELETE' }),
  taskRun: (id: string) => req<TaskRun>(`/api/tasks/${id}/run`, { method: 'POST', body: '{}' }),
  providers: () => req<ProvidersPayload>('/api/providers'),
  setupStatus: () => req<SetupStatus>('/api/setup/status'),
  setupConnect: (provider: 'claude' | 'codex' | 'gemini') =>
    req<{ ok: boolean; message: string }>('/api/setup/connect', {
      method: 'POST',
      body: JSON.stringify({ provider }),
    }),
  setupActivateOllama: () =>
    req<{ ok: boolean; model: string; endpoint: string; status: string }>(
      '/api/setup/activate-ollama',
      { method: 'POST', body: '{}' }
    ),
  setupInstallQwen4: () =>
    req<InstallJobState>('/api/setup/install-qwen4', { method: 'POST', body: '{}' }),
  setupInstallModel: (model_id: string) =>
    req<InstallJobState>('/api/setup/install-model', {
      method: 'POST',
      body: JSON.stringify({ model_id }),
    }),
  setupUninstallModel: (model_id: string) =>
    req<{
      ok: boolean;
      removed: string;
      freed_gb: number;
      active_model: string;
      message: string;
    }>('/api/setup/uninstall-model', {
      method: 'POST',
      body: JSON.stringify({ model_id }),
    }),
  modelsRecommend: (use_case: 'coding' | 'balanced' | 'fast' = 'coding') =>
    req<CatalogResponse>(`/api/models/recommend?use_case=${use_case}`),
  setupTestLocal: () =>
    req<{ ok: boolean; model: string; reply: string; latency_ms: number }>(
      '/api/setup/test-local',
      { method: 'POST', body: '{}' }
    ),
  peerAsk: (body: { target_provider: string; prompt: string; scope?: string; cwd?: string }) =>
    req<{ provider: string; answer: string; local_tokens: number; tokens_saved: number }>(
      '/api/providers/peer-ask',
      { method: 'POST', body: JSON.stringify(body) }
    ),
  localStart: () =>
    req<EngineRuntimeStatus>('/api/local-engine/start', { method: 'POST', body: '{}' }),
  localUnload: () =>
    req<{ unloaded: boolean }>('/api/local-engine/unload', { method: 'POST', body: '{}' }),
  updateLocalConfig: (cfg: LocalEngineConfig) =>
    req<{ local_engine: LocalEngineConfig; status: EngineRuntimeStatus }>(
      '/api/config/local-engine',
      { method: 'PUT', body: JSON.stringify(cfg) }
    ),
  metricsProviders: (days: 1 | 7 | 30 = 1) =>
    req<ProviderMetricsReport>(`/api/metrics/providers?days=${days}`),
  liveSessions: () => req<{ sessions: LiveSession[] }>('/api/sessions/live'),
  handoffsList: (params?: { project?: string; status?: string }) => {
    const qs = new URLSearchParams();
    if (params?.project) qs.set('project', params.project);
    if (params?.status) qs.set('status', params.status);
    const suffix = qs.toString() ? `?${qs.toString()}` : '';
    return req<{ items: SessionHandoff[] }>(`/api/handoffs${suffix}`);
  },
  handoffCapture: (body: {
    live_session_id?: string;
    source_provider?: string;
    target_provider?: string;
    project?: string;
    repo_path?: string;
    title?: string;
    pending_next_steps?: string;
    auto_wip_commit?: boolean;
  }) =>
    req<SessionHandoff>('/api/handoffs/capture', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  handoffComplete: (id: string) =>
    req<{ ok: boolean }>(`/api/handoffs/${id}/complete`, { method: 'POST', body: '{}' }),
  handoffDelete: (id: string) =>
    req<{ ok: boolean }>(`/api/handoffs/${id}`, { method: 'DELETE' }),
  queueStatus: () => req<QueueStatus>('/api/queue/status'),
  queueConfig: (body: { max_concurrent_local_jobs?: number; min_free_ram_mb?: number }) =>
    req<{ ok: boolean; queue: QueueStatus }>('/api/queue/config', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
};

export function fmtTokens(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(2)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
  return String(n);
}

export function fmtCronHuman(cron: string): string {
  if (!cron || cron === 'manual') return 'Quando você pedir';
  const parts = cron.trim().split(/\s+/);
  if (parts.length !== 5) return cron;
  const [min, hour, dom, mon, dow] = parts;
  if (dom === '*' && mon === '*' && dow === '*' && /^\d+$/.test(hour) && /^\d+$/.test(min)) {
    return `Todo dia às ${hour.padStart(2, '0')}:${min.padStart(2, '0')}`;
  }
  if (hour === '*' && dom === '*' && mon === '*' && dow === '*' && /^\d+$/.test(min)) {
    return `A cada hora (minuto ${min.padStart(2, '0')})`;
  }
  return cron;
}

export function fmtModelName(raw: string | null | undefined): string {
  if (!raw) return 'Nenhum';
  const base = raw.split(/[\\/]/).pop() ?? raw;
  const clean = base.replace(/\.gguf$/i, '');
  if (clean.toLowerCase().includes('fable-5')) {
    const quant = clean.match(/(IQ\d_[A-Z]+|Q\d_[A-Z0-9_]+)/i)?.[1];
    return quant ? `Qwen4-35B Coding Fable-5 (${quant})` : 'Qwen4-35B Coding Fable-5';
  }
  return clean;
}

export function fmtTime(iso: string | null | undefined): string {
  if (!iso) return '—';
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso.slice(0, 16);
  return d.toLocaleTimeString('pt-BR', { hour: '2-digit', minute: '2-digit' });
}
