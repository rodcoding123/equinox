import { getLocale } from './i18n';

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
  coder_ready?: boolean;
  coder_online?: boolean;
  coder_model_present?: boolean;
  coder_lazy_load_capable?: boolean;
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
  failure_category?: string | null;
  local_model: string;
  local_model_label?: string | null;
  task_category: string;
  duration_ms: number;
  diff_lines_added: number;
  diff_lines_removed: number;
  tool_errors: number;
  quality_score: number;
  audit_report: string | null;
  verified_patch_sha256?: string | null;
  created_at: string;
  started_at: string | null;
  finished_at: string | null;
}

export interface DiffAuditFinding {
  severity: 'critical' | 'warning' | string;
  file: string;
  line: string;
  issue: string;
  fix: string;
}

export interface DiffAuditReport {
  reviewer: string;
  reviewer_model: string;
  audited_at: string;
  duration_ms: number;
  verdict: 'clean' | 'warnings' | 'critical' | string;
  summary: string;
  findings: DiffAuditFinding[];
}

export interface ProviderBenchmark {
  provider: string;
  label: string;
  top_model: string | null;
  sessions_count: number;
  tasks_count: number;
  billable_tokens: number;
  cache_read_tokens: number;
  avg_tokens_per_task: number;
  cache_hit_pct: number;
  tool_calls: number;
  tool_errors: number;
  tool_error_rate_pct: number;
  friction_loops: number;
  friction_rate_pct: number;
  quality_score: number;
  tokens_saved: number;
  est_usd_saved: number;
  five_hour_burn_tokens: number;
  work_orders_offloaded: number;
  hook_redirects: number;
}

export interface LocalModelBenchmark {
  model: string;
  work_orders: number;
  succeeded: number;
  applied: number;
  failed: number;
  verify_pass_pct: number;
  real_diff_pct: number;
  apply_rate_pct: number;
  avg_steps: number;
  avg_duration_secs: number;
  avg_tokens_per_task: number;
  avg_tokens_per_line: number;
  total_lines_changed: number;
  quality_score: number;
  best_category: string;
}

export interface QuadrantPoint {
  id: string;
  label: string;
  kind: 'frontier' | 'local' | string;
  provider: string;
  avg_tokens_per_task: number;
  quality_score: number;
  tasks_count: number;
}

export interface DailyTrendPoint {
  day: string;
  claude_tokens: number;
  codex_tokens: number;
  gemini_tokens: number;
  saved_tokens: number;
  tasks_count: number;
  work_orders: number;
  avg_quality: number;
}

export interface ProjectBenchmark {
  project: string;
  sessions: number;
  tasks: number;
  billable_tokens: number;
  avg_tokens_per_task: number;
  work_orders: number;
  tokens_saved: number;
  avg_quality: number;
  top_provider: string;
}

export interface CategoryBenchmark {
  category: string;
  label: string;
  tasks: number;
  work_orders: number;
  avg_tokens_per_task: number;
  avg_quality: number;
  local_offload_pct: number;
}

export interface BenchmarkSummary {
  ecosystem_quality_score: number;
  avg_tokens_per_task: number;
  total_tasks: number;
  total_sessions: number;
  total_billable_tokens: number;
  total_tokens_saved: number;
  est_usd_saved: number;
  overall_savings_pct: number;
  overall_friction_pct: number;
  local_work_orders: number;
  local_avg_quality: number;
}

export interface BenchmarkReport {
  window_days: number;
  category_filter: string;
  updated_at: string;
  summary: BenchmarkSummary;
  providers: ProviderBenchmark[];
  local_models: LocalModelBenchmark[];
  quadrant_points: QuadrantPoint[];
  daily_series: DailyTrendPoint[];
  projects: ProjectBenchmark[];
  categories: CategoryBenchmark[];
}

export interface ProviderContextDiet {
  provider: string;
  label: string;
  mcp_count: number;
  mcp_names: string[];
  estimated_mcp_tokens: number;
  rules_file: string;
  rules_words: number;
  rules_tokens: number;
  total_turn0_tokens: number;
  status: 'lean' | 'moderate' | 'bloated' | string;
  notes: string[];
}

export interface ObeseSessionAlert {
  provider: string;
  session_id: string;
  project: string;
  peak_context_tokens: number;
  billable_tokens: number;
  real_tasks: number;
  last_active_at: string;
  recommendation: string;
}

export interface ContextDietAudit {
  audited_at: string;
  total_turn0_tax_tokens: number;
  providers: ProviderContextDiet[];
  obese_sessions: ObeseSessionAlert[];
  five_hour_burn_total: number;
  top_recommendation: string;
}

export interface AttentionAgentItem {
  id: string;
  provider: string;
  project: string;
  repo_path: string | null;
  title: string;
  state: 'needs_attention' | 'working' | 'ready' | string;
  state_reason: string;
  billable_tokens: number;
  obese: boolean;
  dirty_files_count: number;
  last_active_at: string;
  idle_seconds: number;
}

export interface RepoCollisionAlert {
  project: string;
  repo_path: string;
  providers: string[];
  session_count: number;
  dirty_files_preview: string[];
  git_status_unavailable?: boolean;
  coordination_recorded?: boolean;
  partial_lease_coverage?: boolean;
}

export interface AttentionRadar {
  updated_at: string;
  needs_attention_count: number;
  working_count: number;
  ready_count: number;
  active_work_orders: number;
  collisions: RepoCollisionAlert[];
  agents: AttentionAgentItem[];
}

export interface InsightStrength {
  title: string;
  detail: string;
  metric: string;
}

export interface InsightFriction {
  severity: 'high' | 'medium' | 'low' | string;
  title: string;
  detail: string;
  affected_provider: string;
  fix: string;
}

export interface InsightRuleSuggestion {
  title: string;
  scope: string;
  rule_text: string;
  rationale: string;
}

export interface InsightCodeTip {
  project: string;
  title: string;
  detail: string;
  impact: string;
}

export interface InsightHorizon {
  title: string;
  detail: string;
}

export interface InsightsNarrative {
  headline: string;
  at_a_glance: string[];
  whats_working: InsightStrength[];
  friction_patterns: InsightFriction[];
  rule_suggestions: InsightRuleSuggestion[];
  code_and_flow_tips: InsightCodeTip[];
  on_the_horizon: InsightHorizon[];
}

export interface FullInsightReport {
  id: string;
  window_days: number;
  generated_by_model: string;
  trigger_source: string;
  created_at: string;
  html_path: string | null;
  benchmark: BenchmarkReport;
  context_diet: ContextDietAudit;
  narrative: InsightsNarrative;
}

export interface InsightHistoryMeta {
  id: string;
  window_days: number;
  generated_by_model: string;
  trigger_source: string;
  headline: string;
  html_path: string | null;
  created_at: string;
}

export interface InsightsOverviewPayload {
  latest: FullInsightReport | null;
  history: InsightHistoryMeta[];
  config: {
    idle_insights_enabled: boolean;
    idle_insights_min_idle_mins: number;
    idle_insights_cooldown_hours: number;
  };
}

export interface SsotRule {
  id: string;
  title: string;
  content: string;
  scope: string;
  enabled: boolean;
  source: string;
  created_at: string;
  updated_at: string;
}

// ---------- Equinox v3.0 Types ----------

export interface FilterStats {
  cli_filter_enabled: boolean;
  commands_7d: number;
  tokens_saved_7d: number;
  commands_30d: number;
  tokens_saved_30d: number;
}

export interface FilterResult {
  category: string;
  filtered_output: string;
  raw_chars: number;
  filtered_chars: number;
  est_raw_tokens: number;
  est_filtered_tokens: number;
  tokens_saved: number;
  reduction_pct: number;
  full_log_path: string | null;
}

export interface FilterExecution {
  command: string;
  exit_code: number;
  result: FilterResult;
}

export interface McpGatewayServer {
  id: string;
  name: string;
  source_provider: string;
  transport: string;
  command: string | null;
  args: string[];
  url: string | null;
  enabled: boolean;
  absorbed: boolean;
  tool_count: number;
  est_tokens_saved: number;
  last_indexed_at: string | null;
  created_at: string;
}

export interface ProviderGatewaySummary {
  provider: string;
  label: string;
  config_path: string;
  eager_count: number;
  absorbed_count: number;
  eager_tokens_est: number;
  saved_tokens_est: number;
}

export interface GatewayOverview {
  total_servers: number;
  absorbed_servers: number;
  indexed_tools: number;
  current_eager_turn0_tokens: number;
  gateway_meta_tokens: number;
  saved_turn0_tokens: number;
  potential_additional_savings: number;
  providers: ProviderGatewaySummary[];
  servers: McpGatewayServer[];
}

export interface QuotaRadarItem {
  provider: string;
  label: string;
  five_hour_tokens: number;
  five_hour_cap: number;
  usage_pct: number;
  burn_rate_per_hour: number;
  eta_minutes_to_limit: number | null;
  status: 'calm' | 'warm' | 'hot' | 'critical' | string;
  recommended_switch: string | null;
}

export interface QuotaRadarReport {
  updated_at: string;
  items: QuotaRadarItem[];
  coolest_provider: string;
  advice_pt: string;
}

export interface WaterfallTurn {
  turn_no: number;
  label: string;
  input_tokens: number;
  output_tokens: number;
  delta_tokens: number;
  cumulative_context: number;
  tools: string[];
  had_error: boolean;
  is_spike: boolean;
}

export interface SessionWaterfallReport {
  provider: string;
  session_id: string;
  peak_context_tokens: number;
  total_turns: number;
  spike_turn: number | null;
  culprit_summary: string;
  turns: WaterfallTurn[];
}

export interface McpToolUsageRow {
  server: string;
  tool: string;
  qualified: string;
  providers: string[];
  calls: number;
  est_tokens: number;
  avg_tokens_per_call: number;
  share_pct: number;
  errors: number;
}

export interface ToolUsageRow {
  category: string;
  label_pt: string;
  label_en: string;
  tool_name: string;
  is_mcp: boolean;
  providers: string[];
  calls: number;
  est_tokens: number;
  avg_tokens_per_call: number;
  share_pct: number;
  errors: number;
}

export interface WorkTypeUsageRow {
  kind: string;
  label_pt: string;
  label_en: string;
  sessions: number;
  billable_tokens: number;
  share_pct: number;
  est_usd: number;
  top_provider: string;
}

export interface ModelUsageRow {
  model: string;
  provider: string;
  sessions: number;
  billable_tokens: number;
  cache_read_tokens: number;
  output_tokens: number;
  share_pct: number;
  est_usd: number;
}

export interface GranularSinkCallout {
  title_pt: string;
  title_en: string;
  detail_pt: string;
  detail_en: string;
  tokens: number;
}

export interface GranularUsageReport {
  window_days: number;
  updated_at: string;
  sessions_scanned: number;
  total_tool_calls: number;
  total_tool_tokens: number;
  total_mcp_calls: number;
  total_mcp_tokens: number;
  total_billable_tokens: number;
  mcp_tools: McpToolUsageRow[];
  tools: ToolUsageRow[];
  tool_categories: ToolUsageRow[];
  work_types: WorkTypeUsageRow[];
  models: ModelUsageRow[];
  top_sinks: GranularSinkCallout[];
}

export interface KaizenWeekPoint {
  week_label: string;
  tasks: number;
  billable_tokens: number;
  avg_tokens_per_task: number;
  tokens_saved: number;
  avg_quality: number;
}

export interface KaizenExperiment {
  id: string;
  title: string;
  kind: string;
  hypothesis: string;
  linked_rule_id: string | null;
  status: 'active' | 'validated' | 'regressed' | 'reverted' | string;
  baseline_avg_tokens: number;
  baseline_quality: number;
  baseline_friction: number;
  current_avg_tokens: number;
  current_quality: number;
  current_friction: number;
  delta_tokens_pct: number;
  delta_quality: number;
  verdict_note: string;
  started_at: string;
  evaluated_at: string | null;
}

export interface AutoResearchModelScore {
  model: string;
  backend?: string;
  endpoint?: string;
  placement?: ModelPlacement;
  overall_score: number;
  accuracy_pct: number;
  zero_refusal_pct: number;
  avg_latency_ms: number;
  est_tok_per_sec: number;
  vram_clean: boolean;
  tasks_passed: number;
  tasks_total: number;
  notes: string;
}

export interface AutoResearchResult {
  id: string;
  trigger_source: string;
  created_at: string;
  tasks_count: number;
  winner_model: string;
  winner_backend?: string | null;
  winner_endpoint?: string | null;
  summary_pt: string;
  models: AutoResearchModelScore[];
}

export interface KaizenDashboard {
  updated_at: string;
  efficiency_streak_label: string;
  weekly_trend: KaizenWeekPoint[];
  experiments: KaizenExperiment[];
  validated_count: number;
  active_count: number;
  regressed_count: number;
  latest_autoresearch: AutoResearchResult | null;
  cli_filter_commands_7d: number;
  cli_filter_tokens_saved_7d: number;
}

export interface DistilledProposal {
  title: string;
  scope: string;
  kind: string;
  rule_text: string;
  evidence_count: number;
  sample_quotes: string[];
  rationale: string;
}

export interface DistillCorrectionsResponse {
  scanned_sessions: number;
  corrections_found: number;
  generated_by_model: string;
  proposals: DistilledProposal[];
}

export interface AgentFileLease {
  id: string;
  repo_path: string;
  file_pattern: string;
  holder_provider: string;
  holder_session: string;
  reason: string;
  expires_at: string;
  created_at: string;
}

export interface AgentMessage {
  id: string;
  from_provider: string;
  to_provider: string;
  project: string;
  subject: string;
  body: string;
  thread_id: string;
  kind?: 'note' | 'coordination' | 'handoff';
  status: string;
  created_at: string;
  delivery_generation?: number;
}

export interface Mission {
  id: string;
  title: string;
  objective: string;
  repo_path: string;
  status: string;
  created_at: string;
  updated_at: string;
}

export interface MissionNode {
  id: string;
  mission_id: string;
  title: string;
  spec: string;
  files_hint: string[];
  verify_cmd: string | null;
  assigned_engine: string;
  depends_on: string[];
  status: 'blocked' | 'ready' | 'running' | 'done' | 'failed' | string;
  work_order_id: string | null;
  output_summary: string | null;
  position_idx: number;
}

export interface MissionWithNodes {
  mission: Mission;
  nodes: MissionNode[];
  progress_pct: number;
  ready_count: number;
  running_count: number;
  done_count: number;
}

export interface TopologySessionBrief {
  id: string;
  provider: string;
  project: string;
  repo_path: string | null;
  git_branch: string | null;
  dirty_files_count: number;
  state: 'working' | 'needs_attention' | 'idle' | string;
  waiting_for_user?: boolean;
  activity_pt: string;
  last_active_label: string;
  billable_tokens: number;
  model: string | null;
}

export interface TopologyProviderNode {
  provider: 'claude' | 'codex' | 'gemini' | string;
  label: string;
  state: 'working' | 'attention' | 'idle' | string;
  active_count: number;
  attention_count: number;
  current_project: string | null;
  current_activity_pt: string;
  meta_pt: string;
  owns_local_job: boolean;
  sessions: TopologySessionBrief[];
  // v5.8.0 Live Economics + Weekly Quota + Adaptive Level
  currency?: string;
  usd_to_brl?: number;
  monthly_plan_usd?: number;
  tokens_30d?: number;
  api_value_30d_usd?: number;
  roi_multiplier?: number;
  cost_per_1m_usd?: number;
  value_verdict_pt?: string;
  weekly_used_pct?: number;
  reset_day_label_pt?: string;
  reset_countdown_pt?: string;
  weekly_status?: string;
  weekly_status_label_pt?: string;
  weekly_data_source?: 'live_telemetry' | 'mcp_report' | 'user_calibrated' | 'estimated_api' | string;
  adaptive_level?: number;
  adaptive_probe_level?: number | null;
}

export interface LocalQueueItem {
  id: string;
  position: number;
  status: 'running' | 'queued' | string;
  title: string;
  project: string;
  requested_by: string;
  steps_taken: number;
  max_steps: number;
  last_step_pt: string;
  elapsed_secs: number;
  created_at: string;
}

export interface RecentLocalJob {
  id: string;
  kind?: string;
  title: string;
  project: string;
  requested_by: string;
  status: string;
  duration_secs: number;
  quality_score: number;
  tokens_saved: number;
  finished_label: string;
}

export interface ActiveWorkOffer {
  provider: string;
  provider_label: string;
  project: string;
  repo_path: string | null;
  dirty_files: number;
  gpu_model: string;
  vram_free_gb: number;
  gpu_idle_mins: number;
  level_code: string;
  whisper_pt: string;
  created_at: string;
  expires_at: string;
}

export interface ShadowReviewItem {
  id: string;
  kind?: string;
  kind_label_pt?: string;
  target_file?: string | null;
  provider: string;
  project: string;
  repo_path: string;
  diff_hash: string;
  model: string;
  summary_pt: string;
  findings_md: string;
  tokens_saved: number;
  duration_ms: number;
  created_at: string;
}

export interface ActiveEconomyStatus {
  enabled: boolean;
  shadow_copilot_enabled: boolean;
  running_shadow: boolean;
  current_action_pt: string | null;
  gpu_idle_mins: number;
  active_ai_sessions?: number;
  gpu_busy?: boolean;
  recruitment_status?: 'working' | 'recruiting' | 'underutilized' | 'idle';
  recruitment_note_pt?: string;
  recruitment_note_en?: string;
  active_offers: ActiveWorkOffer[];
  recent_shadows: ShadowReviewItem[];
  total_offers_sent: number;
  total_shadow_runs: number;
  total_tokens_saved: number;
  last_patrol_at: string | null;
  last_solicitation_pt: string | null;
}

export type ModelPlacement = 'vram_only' | 'vram_ram' | 'vram_ram_nvme' | 'unknown';

export interface MagnitudeHardwareSnapshot {
  detected: boolean;
  source: string;
  gpu_name: string | null;
  vram_total_mb: number | null;
  ram_total_mb: number | null;
  ram_budget_mb: number | null;
  nvme_read_mb_s: number | null;
  tier_summary: string;
  probed_at: string;
}

export interface MagnitudeTopologyStatus {
  installed: boolean;
  online: boolean;
  endpoint: string;
  dashboard_url: string;
  models_count: number;
  models: string[];
  coder_lane_active: boolean;
  tier_summary: string | null;
}

export interface LocalGpuTopologyNode {
  model: string;
  coder_model?: string | null;
  coder_model_label?: string | null;
  dual_lane_active?: boolean;
  model_placement?: ModelPlacement;
  magnitude?: MagnitudeTopologyStatus | null;
  engine_status: string;
  busy: boolean;
  arena_running: boolean;
  arena_status_pt: string | null;
  arena_percent: number;
  max_concurrent: number;
  running_count: number;
  queued_count: number;
  pressure: 'smooth' | 'busy' | 'tight' | 'protected' | string;
  pressure_summary_pt: string;
  vram_free_mb: number | null;
  vram_total_mb: number | null;
  ram_free_mb: number;
  ram_total_mb: number;
  running_jobs: LocalQueueItem[];
  queued_jobs: LocalQueueItem[];
  recent_jobs: RecentLocalJob[];
  active_economy?: ActiveEconomyStatus;
}

export interface HubTopologyNode {
  active_ais: number;
  leases_count: number;
  unread_messages: number;
  pending_handoffs: number;
  notes_count: number;
  memories_count: number;
  tokens_saved_total: number;
}

export interface LiveTopologySnapshot {
  generated_at: string;
  providers: TopologyProviderNode[];
  hub: HubTopologyNode;
  local_gpu: LocalGpuTopologyNode;
}

export interface SpawnedSession {
  id: string;
  target_provider: 'claude' | 'codex' | 'gemini' | 'local' | string;
  requested_by: string;
  model: string | null;
  repo_path: string;
  project: string;
  title: string;
  prompt: string;
  mode: string;
  status: string;
  external_session_id: string | null;
  output_summary: string | null;
  error: string | null;
  created_at: string;
  started_at: string | null;
  finished_at: string | null;
}

export interface MasterChannelsStatus {
  claude_cli: boolean;
  codex_cli: boolean;
  agy_cli: boolean;
  gemini_cli: boolean;
  antigravity_relay_seen_at: string | null;
  antigravity_relay_online: boolean;
}

export interface MasterRelayStatus {
  auto_wake_enabled: boolean;
  channels: MasterChannelsStatus;
  last_patrol_at: string | null;
  auto_wakes_triggered: number;
  expired_leases_cleaned: number;
  expiring_soon_leases?: number;
  urgent_unread_peer_messages: number;
  pending_dispatch_count: number;
  recent_sessions: SpawnedSession[];
  last_action_pt: string | null;
  antigravity_relay_prompt: string;
}

export interface OrchestratorOverview {
  leases: AgentFileLease[];
  messages: AgentMessage[];
  missions: MissionWithNodes[];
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

export interface WorkOrderDiagnostics {
  phase_breakdown_ms: {
    llm_ms: number;
    tool_ms: number;
    verify_ms: number;
    guard_ms: number;
    harness_ms: number;
    accounted_ms: number;
    unaccounted_ms: number;
    total_ms: number;
  };
  llm_turns: number;
  tool_calls: number;
  guard_events: number;
  verify_runs: number;
  avg_tok_per_sec: number | null;
  failure_bucket: string | null;
  log_path: string | null;
}

export interface WorkOrdersDiagnosticsSummary {
  total: number;
  succeeded: number;
  applied: number;
  failed: number;
  success_rate_pct: number;
  failure_buckets: Array<{
    bucket: string;
    label_pt: string;
    label_en: string;
    count: number;
    pct: number;
    sample_ids: string[];
  }>;
  by_model: Array<{
    model_label: string;
    total: number;
    succeeded: number;
    failed: number;
    avg_duration_ms: number;
    avg_tokens_out: number;
  }>;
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

/** L-01 + H-01: Redacted public API response DTO (mirrors Rust `PublicLocalEngineConfig` — zero credentials!). */
export interface LocalEngineConfig {
  mode: string;
  endpoint: string;
  model: string;
  primary_backend?: string | null;
  coder_model: string | null;
  coder_endpoint: string | null;
  coder_backend: string | null;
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

/** Credential-bearing update payload used exclusively for PUT `/api/config/local-engine`. */
export interface LocalEngineConfigUpdate extends LocalEngineConfig {
  api_key?: string | null;
  coder_api_key?: string | null;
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
  job_id?: number;
  instance_id?: string;
  revision?: number;
  outcome_code?: string;
  model_name?: string;
  backend?: string;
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
  terse_mode?: 'off' | 'direct' | 'ultra' | string;
  offload_skill_installed: boolean;
  enforce_hooks: boolean;
  hooks_installed: boolean;
  hooks_providers: string[];
  autostart_enabled: boolean;
  ollama_installed: boolean;
  ollama_models: string[];
  lmstudio_installed: boolean;
  llama_server_installed: boolean;
  magnitude_installed?: boolean;
  magnitude_online?: boolean;
  magnitude_endpoint?: string;
  magnitude_models?: string[];
  magnitude_model_labels?: Record<string, string>;
  magnitude_hardware?: MagnitudeHardwareSnapshot | null;
  coder_model?: string | null;
  coder_endpoint?: string | null;
  coder_backend?: string | null;
  dual_lane_active?: boolean;
  model_placement?: ModelPlacement;
  privacy_note_magnitude_pt?: string;
  privacy_note_magnitude_en?: string;
  local_ready: boolean;
  coder_ready?: boolean;
  active_local_model: string;
  active_local_endpoint: string;
  configured_local_endpoint?: string;
  install_job: InstallJobState;
}

export interface BenchmarkScore {
  label: string;
  benchmark: string;
  score: number;
  display: string;
  source?: string;
}

export interface ModelAxisScores {
  code: number;
  agents: number;
  reasoning: number;
  efficiency: number;
  overall: number;
}

export interface LiveModelIntel {
  hf_likes: number | null;
  hf_downloads: number | null;
  hf_trending: number | null;
  aider_polyglot_pct: number | null;
  evalplus_humaneval_pct: number | null;
  evalplus_mbpp_pct: number | null;
  aa_intelligence_index: number | null;
  aa_coding_index: number | null;
  aa_speed_tps: number | null;
  sources: string[];
}

export interface LocalPerfStats {
  tasks_run: number;
  avg_quality: number;
  avg_duration_secs: number;
  success_rate_pct: number;
}

export interface HfDiscoveredGem {
  repo_id: string;
  ollama_pull_ref: string;
  display_name: string;
  architecture: string;
  params_b: number;
  est_q4_gb: number;
  context_k: number;
  likes: number;
  downloads: number;
  trending_score: number;
  gem_score: number;
  fit: 'ideal' | 'good' | 'tight' | 'too_heavy' | string;
  fit_label: string;
  why_gem_pt: string;
  already_installed: boolean;
  installed_tag?: string;
  active: boolean;
  /** F-H02: Canonical loopback Ollama endpoint bound to this gem. */
  target_endpoint?: string;
}

export interface UserProfileConfig {
  role: string;
  priority: string;
  language: string;
  multitask_load: string;
  stacks: string[];
  focus_note: string;
}

export interface TaskMixSlice {
  category: string;
  label_pt: string;
  count: number;
  share_pct: number;
}

export interface ArenaModelEvidence {
  model: string;
  best_score: number;
  avg_tps: number;
  blind_wins: number;
  judge_score: number | null;
  runs_count: number;
  latest_suite: string;
}

export interface ResolvedUserProfile {
  configured: UserProfileConfig;
  effective_role: string;
  effective_role_label_pt: string;
  effective_priority: string;
  effective_priority_label_pt: string;
  effective_language: string;
  effective_language_label_pt: string;
  effective_multitask: string;
  effective_multitask_label_pt: string;
  detected_stacks: string[];
  task_mix: TaskMixSlice[];
  connected_providers: string[];
  coolest_provider: string;
  active_local_model: string;
  arena_tested_count: number;
  confidence_pct: number;
  auto_inferred: boolean;
  signals_summary_pt: string;
}

export interface LocalDuoPick {
  id: string;
  name: string;
  role_label_pt: string;
  size_gb: number;
  fit?: string;
  fit_label: string;
  profile_match: number;
  why_pt: string;
  already_installed: boolean;
  installed_tag?: string;
  active: boolean;
  backend?: string;
  placement?: ModelPlacement;
  verified_score?: number | null;
  source_ref?: string;
  target_endpoint?: string;
}

export interface LocalDuoRecommendation {
  daily_driver: LocalDuoPick;
  heavy_hitter: LocalDuoPick | null;
  max_capacity?: LocalDuoPick | null;
  rationale_pt: string;
}

export interface AiSquadScenario {
  id: string;
  task_pt: string;
  best_ai: 'claude' | 'codex' | 'gemini' | 'local' | string;
  best_label: string;
  fallback_label: string;
  why_pt: string;
  cost_hint: string;
  is_local_free: boolean;
}

export interface ProfileAdvisorReport {
  profile: ResolvedUserProfile;
  local_duo: LocalDuoRecommendation | null;
  squad: AiSquadScenario[];
  headline_pt: string;
  next_tip_pt: string;
}

export interface ModelRecommendation {
  id: string;
  name: string;
  family: string;
  architecture: string;
  params_label: string;
  context_k: number;
  license: string;
  tier: 'mainstream' | 'hidden_gem' | 'specialist' | string;
  tagline: string;
  reason: string;
  tradeoff: string;
  install_method: string;
  source_ref: string;
  hf_repo: string | null;
  size_gb: number;
  kv_cache_gb: number;
  total_vram_needed_gb: number;
  ram_spill_gb: number;
  vram_headroom_gb: number;
  speed_hint: string;
  highlights: string[];
  best_for: string[];
  scores: ModelAxisScores;
  benchmarks: BenchmarkScore[];
  live_intel: LiveModelIntel | null;
  local_perf: LocalPerfStats | null;
  profile_match: number;
  profile_reasons_pt: string[];
  arena_perf: ArenaModelEvidence | null;
  fit: 'ideal' | 'good' | 'tight' | 'too_heavy' | string;
  fit_label: string;
  fit_detail_pt: string;
  why_for_you_pt: string;
  placement?: ModelPlacement;
  recommended_backend?: string;
  /** F-H02: Canonical target endpoint identity (preserving case-sensitive gateway prefixes). */
  target_endpoint?: string;
  recommended: boolean;
  already_installed: boolean;
  /** C13-H01: Exact resolved tag observed in backend inventory (frozen into uninstall confirmations). */
  installed_tag?: string;
  active: boolean;
  /** R3-MAG: Real hardware-assessed telemetry from `magnitude models recommend --json`. */
  magnitude_assessed?: boolean;
  speculative_method?: string | null;
  estimated_tps?: number | null;
  residency_mode?: string | null;
}

export interface CatalogResponse {
  use_case: string;
  hardware_tier_label: string;
  effective_vram_gb: number;
  usable_vram_gb: number;
  ram_gb: number;
  advisor_headline_pt: string;
  advisor_detail_pt: string;
  active_sources: string[];
  aa_key_configured: boolean;
  intel_updated_at: string | null;
  profile: ResolvedUserProfile | null;
  local_duo: LocalDuoRecommendation | null;
  ai_squad: AiSquadScenario[];
  next_tip_pt: string | null;
  models: ModelRecommendation[];
  hf_gems: HfDiscoveredGem[];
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
  git_discovery_error?: string | null;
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

export interface OmbroItem {
  id: string;
  provider: string;
  project: string;
  state: 'needs_you' | 'running' | 'ready' | 'inbox' | 'lease' | string;
  title: string;
  title_en?: string;
  detail: string;
  detail_en?: string;
  age_label: string;
  age_label_en?: string;
}

export interface OmbroSnapshot {
  generated_at: string;
  mood: 'calm' | 'working' | 'attention' | string;
  headline_pt: string;
  headline_en?: string;
  suggested_next_pt: string;
  suggested_next_en?: string;
  needs_you_count: number;
  running_count: number;
  ready_count: number;
  unread_inbox_count: number;
  active_leases_count: number;
  coolest_provider: string;
  used_local_gpu: boolean;
  model_used: string | null;
  items: OmbroItem[];
}

export interface MissionTemplateStep {
  title: string;
  role: string;
  spec_template: string;
  assigned_engine: string;
  depends_on_indices: number[];
  verify_cmd?: string | null;
}

export interface MissionTemplate {
  id: string;
  name: string;
  description: string;
  category: string;
  built_in: boolean;
  steps: MissionTemplateStep[];
  created_at: string;
}

export interface ProjectNote {
  name: string;
  path: string;
  content: string;
  updated_at: string;
}

export interface RemoteStatus {
  enabled: boolean;
  listening_all_interfaces: boolean;
  port: number;
  pin?: string;
  lan_ip: string | null;
  tailscale_ip: string | null;
  preferred_url: string;
  pair_url?: string;
  qr_svg?: string;
  ombro_notifications: boolean;
  hint_pt: string;
}

export interface ReviewCard {
  id: string;
  project: string;
  repo_path: string;
  source_kind: string;
  source_ref: string;
  reviewer_engine: string;
  verdict: 'safe' | 'check' | 'blocker' | string;
  headline_pt: string;
  changes_pt: string[];
  risks_pt: string[];
  files_changed: number;
  lines_added: number;
  lines_removed: number;
  approved: boolean;
  created_at: string;
}

export interface AgoraBlocker {
  id: string;
  kind: 'collision' | 'needs_you' | 'review' | string;
  project: string;
  project_key?: string | null;
  title_pt: string;
  title_en?: string;
  detail_pt: string;
  detail_en?: string;
  action_label: string;
  repo_path: string | null;
  ref_id: string | null;
  files_preview?: string[];
  git_status_unavailable?: boolean;
  coordination_recorded?: boolean;
  partial_lease_coverage?: boolean;
}

export interface ProviderLanePulse {
  provider: 'claude' | 'codex' | 'gemini' | 'local' | string;
  label: string;
  state: 'attention' | 'working' | 'review' | 'idle' | 'none' | string;
  session_count: number;
  status_pt: string;
  detail_pt: string;
  detail_en?: string;
}

export interface PeerReviewVote {
  reviewer: string;
  verdict: 'safe' | 'check' | 'blocker' | 'incomplete' | string;
  headline_pt: string;
  changes_pt: string[];
  risks_pt: string[];
  duration_ms: number;
  error: string | null;
}

export interface CouncilReviewResult {
  consensus: 'unanimous_pass' | 'single_pass' | 'partial_pass' | 'clean_tree' | 'disagreement' | 'blocker' | 'incomplete' | string;
  disagreement_pt: string | null;
  card: ReviewCard;
  votes: PeerReviewVote[];
  notified_author: boolean;
  coverage_pct?: number;
  files_covered?: number;
  files_total?: number;
  untracked_files?: string[];
  diff_fingerprint?: string;
  deduplicated?: boolean;
}

export interface ProjectPulse {
  project_key?: string;
  project: string;
  repo_path: string | null;
  providers: string[];
  provider_lanes?: ProviderLanePulse[];
  session_count: number;
  state: 'attention' | 'working' | 'handoff' | 'calm' | string;
  state_label_pt: string;
  headline_pt: string;
  headline_en?: string;
  status_pt: string;
  summarized_by_gpu: boolean;
  dirty_files_count: number;
  has_collision: boolean;
  coordinated_by_equinox?: boolean;
  has_obese_session: boolean;
  context_health_pct?: number;
  peak_session_tokens?: number;
  wiki_exists: boolean;
  last_active_label: string;
  pending_handoff: SessionHandoff | null;
  latest_review: ReviewCard | null;
  sessions: AttentionAgentItem[];
  recent_deliveries: WorkOrder[];
}

export interface AgoraSnapshot {
  generated_at: string;
  pulse_headline_pt: string;
  recommended_ai_pt: string;
  tokens_saved_total: number;
  active_projects_count: number;
  blockers: AgoraBlocker[];
  projects: ProjectPulse[];
  quotas: QuotaRadarItem[];
  coolest_provider: string;
  coolest_provider_id?: string;
  gateway_servers_count: number;
  gateway_recoverable_tokens: number;
  context_mode_blobs: number;
  context_mode_tokens_saved: number;
  needs_gpu_summary: boolean;
}

export interface WikiPage {
  name: string;
  path: string;
  content: string;
  updated_at: string;
}

export interface CodeSymbol {
  file: string;
  line: number;
  kind: string;
  name: string;
  signature: string;
  snippet: string | null;
}

export interface CodeMapSummary {
  repo_path: string;
  map_path: string;
  files_scanned: number;
  symbols_indexed: number;
  routes_found: number;
  markdown_preview: string;
  duration_ms: number;
}

export interface ProviderEconomics {
  provider: string;
  label: string;
  monthly_plan_usd: number;
  window_plan_usd: number;
  api_equivalent_usd: number;
  projected_30d_api_usd: number;
  roi_multiplier: number;
  input_usd: number;
  cache_read_usd: number;
  output_usd: number;
  cache_savings_usd: number;
  tasks_count: number;
  sessions_count: number;
  billable_tokens?: number;
  cost_per_1m_usd?: number;
  cost_per_task_usd: number;
  top_model: string | null;
  verdict: 'great_value' | 'balanced' | 'underused' | 'free' | string;
  advice_pt: string;
  advice_en?: string;
}

// v5.8.0 Adaptive Economics, Resource Budget Envelope & Staggered Weekly Quota Coordinator
export interface ResourceBudgetConfig {
  preset: 'gentle' | 'balanced' | 'turbo' | 'custom' | string;
  adaptive_enabled: boolean;
  min_free_ram_gb: number;
  max_vram_pct: number;
  max_cpu_pct: number;
  max_gpu_util_pct: number;
  max_level_cap: number;
  allow_probe_when_idle: boolean;
}

export interface WeeklyQuotaConfig {
  plan_bundle: 'trio_200' | 'trio_20' | 'custom' | string;
  claude_reset_weekday: number;
  codex_reset_weekday: number;
  gemini_reset_weekday: number;
  claude_weekly_cap: number;
  codex_weekly_cap: number;
  gemini_weekly_cap: number;
}

export interface ProviderWeeklyQuota {
  provider: string;
  label: string;
  monthly_plan_usd: number;
  reset_weekday: number;
  reset_day_label_pt: string;
  last_reset_at: string;
  next_reset_at: string;
  hours_until_reset: number;
  reset_countdown_pt: string;
  week_elapsed_pct: number;
  weekly_tokens_used: number;
  weekly_cap_tokens: number;
  weekly_used_pct: number;
  pacing_delta_pct: number;
  status: 'use_or_lose' | 'surplus' | 'on_pace' | 'hot' | 'critical' | string;
  status_label_pt: string;
  recommended_action_pt: string;
  recommended_peer_fallback: string | null;
  strength_hint_pt: string;
  // v5.10.0 live telemetry / MCP calibration
  tier_id?: string;
  tier_name?: string;
  data_source?: 'live_telemetry' | 'mcp_report' | 'user_calibrated' | 'estimated_api' | string;
  data_source_label_pt?: string;
  weekly_api_usd_used?: number;
  weekly_api_cap_usd?: number;
  reset_exact_label_pt?: string;
  reported_at?: string | null;
}

export interface PlanTierSpec {
  id: string;
  provider: string;
  name: string;
  monthly_usd: number;
  monthly_api_capacity_usd: number;
  weekly_api_capacity_usd: number;
  note_pt: string;
}

export interface ProviderDemandBrief {
  provider: string;
  label: string;
  api_usd_30d: number;
  share_pct: number;
  current_tier_id: string;
  current_monthly_usd: number;
  tasks_30d: number;
}

export interface PlanComboEvaluation {
  id: string;
  label_pt: string;
  claude_tier: string;
  claude_name: string;
  claude_usd: number;
  codex_tier: string;
  codex_name: string;
  codex_usd: number;
  gemini_tier: string;
  gemini_name: string;
  gemini_usd: number;
  monthly_cost_usd: number;
  coverage_pct: number;
  savings_vs_current_monthly_usd: number;
  savings_vs_current_annual_usd: number;
  effective_roi_multiplier: number;
  distinct_paid_providers: number;
  efficiency_score: number;
  rationale_pt: string;
  badge_pt: string | null;
}

export interface PlanPortfolioOptimizer {
  generated_at: string;
  measured_30d_api_usd: number;
  local_gpu_offload_potential_pct: number;
  spillover_flex_pct: number;
  current_monthly_usd: number;
  current_coverage_pct: number;
  tiers_catalog: PlanTierSpec[];
  provider_demands: ProviderDemandBrief[];
  current_eval: PlanComboEvaluation;
  best_value: PlanComboEvaluation;
  leanest_viable: PlanComboEvaluation;
  max_per_dollar: PlanComboEvaluation;
  pareto_frontier: PlanComboEvaluation[];
  summary_pt: string;
}

export interface WeeklyCoordinatorSummary {
  plan_bundle: string;
  total_monthly_usd: number;
  providers: ProviderWeeklyQuota[];
  priority_provider: string;
  priority_label: string;
  conserve_providers: string[];
  distinct_reset_days: number;
  coordinator_headline_pt: string;
  trio_economics_note_pt: string;
}

export interface AdaptiveLevelSpec {
  level: number;
  code: string;
  name_pt: string;
  max_files: number;
  max_file_lines: number;
  max_spec_chars: number;
  sla_secs: number;
  verify_required: boolean;
  examples_pt: string;
}

export interface BudgetEnvelopeStatus {
  captured_at: string;
  adaptive_enabled: boolean;
  preset: string;
  within_budget: boolean;
  headroom_pct: number;
  gpu_idle_opportunity_pct: number;
  blocking_reason_pt: string | null;
  ram_free_gb: number;
  ram_total_gb: number;
  ram_used_pct: number;
  vram_used_pct: number | null;
  vram_used_gb: number | null;
  vram_total_gb: number | null;
  gpu_util_pct: number | null;
  cpu_load_pct: number;
  active_ai_sessions: number;
  local_queue_busy: boolean;
  load_level: 'calm' | 'moderate' | 'heavy' | string;
  summary_pt: string;
  model_placement?: ModelPlacement;
  estimated_ram_spill_gb?: number;
}

export interface AdaptiveProfileView {
  provider: string;
  provider_label: string;
  local_model: string;
  is_active_model: boolean;
  current_level: number;
  effective_level: number;
  sweet_spot_level: number | null;
  probe_level: number | null;
  manual_override_level: number | null;
  level_spec: AdaptiveLevelSpec;
  consecutive_wins: number;
  consecutive_losses: number;
  probe_wins: number;
  total_runs: number;
  first_pass_rate_pct: number;
  rework_rate_pct: number;
  avg_quality_score: number;
  gross_saved_usd: number;
  review_and_rework_usd: number;
  total_net_roi_usd: number;
  avg_net_roi_usd: number;
  status_badge: string;
  last_transition_reason: string;
  directive_preview: string;
  cooldown_until: string | null;
  updated_at: string;
}

export interface FrontierCurvePoint {
  provider: string;
  local_model: string;
  model_label?: string;
  level: number;
  level_code: string;
  runs: number;
  unverified_runs?: number;
  verified_runs?: number;
  first_pass_pct: number;
  rework_pct: number;
  avg_duration_s: number;
  avg_quality: number;
  avg_gross_usd: number;
  avg_review_usd: number;
  avg_net_roi_usd: number;
  total_net_roi_usd: number;
  verdict: 'otimo' | 'lucrativo' | 'equilibrio' | 'saturado' | 'calibrando' | string;
}

export interface AdaptiveTrajectoryRow {
  id: string;
  work_order_id: string;
  provider: string;
  local_model: string;
  level: number;
  task_category: string;
  repo_path: string;
  files: string[];
  files_count: number;
  spec_chars: number;
  duration_ms: number;
  quality_score: number;
  verify_passed: boolean | null;
  applied: boolean;
  first_pass_ok: boolean;
  rework_detected: boolean;
  rework_reason: string | null;
  gross_saved_usd: number;
  spec_review_cost_usd: number;
  rework_cost_usd: number;
  energy_cost_usd: number;
  net_roi_usd: number;
  system_load_level: string;
  gpu_util_pct: number | null;
  ram_used_pct: number;
  cpu_load_pct: number;
  created_at: string;
}

export interface AdaptiveSummaryTotals {
  total_trajectories: number;
  total_gross_usd: number;
  total_review_rework_usd: number;
  total_energy_usd: number;
  total_net_roi_usd: number;
  overall_first_pass_pct: number;
  overall_rework_pct: number;
  rework_events_caught: number;
}

export interface AdaptiveDashboard {
  generated_at: string;
  active_local_model: string;
  currency: 'USD' | 'BRL' | string;
  usd_to_brl: number;
  budget: ResourceBudgetConfig;
  weekly_quota: WeeklyQuotaConfig;
  weekly_coordinator: WeeklyCoordinatorSummary;
  portfolio_optimizer?: PlanPortfolioOptimizer;
  envelope: BudgetEnvelopeStatus;
  levels: AdaptiveLevelSpec[];
  profiles: AdaptiveProfileView[];
  curve: FrontierCurvePoint[];
  trajectory: AdaptiveTrajectoryRow[];
  insights_pt: string[];
  summary_totals: AdaptiveSummaryTotals;
  summary_totals_7d?: AdaptiveSummaryTotals;
  summary_totals_30d?: AdaptiveSummaryTotals;
}

export interface ProjectEconomics {
  project: string;
  api_equivalent_usd: number;
  share_pct: number;
  tasks_count: number;
  sessions_count: number;
  cost_per_task_usd: number;
  top_provider: string;
  local_savings_usd: number;
  is_other_bucket?: boolean;
  other_count?: number;
}

export interface GuardHookStatus {
  installed: boolean;
  hook_path: string;
  binary_path: string | null;
  binary_exists: boolean;
  reachable: boolean;
  has_other_hooks: boolean;
  repo_path: string;
}

export interface GuardReport {
  passed: boolean;
  staged_only: boolean;
  files_scanned: number;
  risks: string[];
  warnings: string[];
  has_secrets: boolean;
  incomplete_coverage: boolean;
  coverage_complete: boolean;
}

export interface ModelEconomics {
  model: string;
  provider: string;
  sessions: number;
  tasks: number;
  billable_tokens: number;
  cache_read_tokens: number;
  api_equivalent_usd: number;
  cost_per_task_usd: number;
}

export interface DailyCostPoint {
  day: string;
  label: string;
  claude_usd: number;
  codex_usd: number;
  gemini_usd: number;
  total_usd: number;
  saved_usd: number;
}

export interface CostMix {
  input_usd: number;
  cache_read_usd: number;
  output_usd: number;
  input_pct: number;
  cache_read_pct: number;
  output_pct: number;
}

export interface SavingsBreakdown {
  local_gpu_savings_usd: number;
  local_gpu_power_usd: number;
  cli_and_context_savings_usd: number;
  shadow_and_shared_savings_usd?: number;
  cache_savings_usd: number;
  direct_equinox_saved_usd: number;
  total_value_protected_usd: number;
}

export interface SavingsOpportunity {
  id: string;
  title_pt: string;
  title_en?: string;
  detail_pt: string;
  detail_en?: string;
  est_monthly_usd: number;
  action_kind: 'gateway' | 'plan' | 'terse' | 'local' | string;
}

export interface EconomicsReport {
  window_days: number;
  updated_at: string;
  currency: 'USD' | 'BRL' | string;
  usd_to_brl: number;
  api_equivalent_usd: number;
  projected_30d_api_usd: number;
  monthly_subscriptions_usd: number;
  window_subscriptions_usd: number;
  roi_multiplier: number;
  net_value_usd: number;
  total_tasks: number;
  cost_per_task_usd: number;
  savings: SavingsBreakdown;
  potential_monthly_savings_usd: number;
  cost_mix: CostMix;
  providers: ProviderEconomics[];
  projects: ProjectEconomics[];
  tail_projects?: ProjectEconomics[];
  models: ModelEconomics[];
  daily: DailyCostPoint[];
  opportunities: SavingsOpportunity[];
}

export interface SystemPerfStats {
  equinox_rss_mb: number;
  cache_hits: number;
  cache_misses: number;
  hit_rate_pct: number;
  warm_keys_count: number;
  warm_keys: string[];
  last_warm_ms: number;
  last_warm_at: string | null;
}

export interface ArenaTask {
  id: string;
  suite: string;
  title: string;
  category: string;
  prompt: string;
  must_contain: string[];
  must_not_contain: string[];
  require_json: boolean;
  max_words: number | null;
  weight: number;
  enabled: boolean;
  is_builtin: boolean;
  curated_by: string;
  created_at: string;
  updated_at: string;
}

export interface ArenaCheckResult {
  label: string;
  passed: boolean;
}

export interface ArenaTaskOutcome {
  task_id: string;
  task_title: string;
  category: string;
  weight: number;
  quality_score: number;
  speed_score: number;
  total_score: number;
  passed_checks: number;
  total_checks: number;
  checks: ArenaCheckResult[];
  duration_ms: number;
  tokens_per_sec: number;
  output_tokens: number;
  output_preview: string;
  error: string | null;
  correctness_score?: number;
  compliance_score?: number;
  resilience_score?: number;
  efficiency_score?: number;
  strict_passed?: boolean;
  verified_by?: string;
}

export interface ArenaSystemContext {
  captured_at: string;
  gpu_util_pct: number | null;
  vram_used_gb: number | null;
  vram_total_gb: number | null;
  ram_used_gb: number;
  ram_total_gb: number;
  ram_used_pct: number;
  cpu_load_pct: number;
  active_ai_sessions: number;
  load_level: 'calm' | 'moderate' | 'heavy' | string;
  label_pt: string;
  label_en?: string;
}

export interface CloudBenchmarkTarget {
  id: string;
  provider: 'claude' | 'codex' | 'gemini' | string;
  provider_label: string;
  model: string;
  display_label: string;
  installed: boolean;
  reasoning_effort?: string | null;
  note_pt: string;
}

export interface ArenaModelResult {
  model: string;
  rank: number;
  overall_score: number;
  quality_avg: number;
  speed_avg_tps: number;
  avg_latency_secs: number;
  checks_passed: number;
  checks_total: number;
  pass_rate_pct: number;
  tasks: ArenaTaskOutcome[];
  system_context?: ArenaSystemContext | null;
  tested_at?: string | null;
  reused_from_run_id?: string | null;
  correctness_avg?: number;
  compliance_avg?: number;
  resilience_avg?: number;
  efficiency_avg?: number;
  strict_pass_count?: number;
  strict_pass_rate_pct?: number;
  provider_kind?: 'local' | 'claude' | 'codex' | 'gemini' | string;
  resolved_model?: string | null;
  total_input_tokens?: number;
  total_output_tokens?: number;
  est_cost_usd?: number;
  endpoint_base?: string;
  origin_inferred_legacy?: boolean;
  legacy_tasks_omitted?: boolean;
}

export interface ArenaJudgeVerdict {
  judge_provider: string;
  judged_at: string;
  summary_pt: string;
  model_scores: Record<string, number>;
  model_notes: Record<string, string>;
}

export interface ArenaRunResult {
  id: string;
  suite: string;
  suite_label_pt: string;
  suite_label_en?: string;
  models_tested: string[];
  tasks_count: number;
  winner_model: string | null;
  summary_pt: string;
  summary_en?: string;
  duration_secs: number;
  cancelled: boolean;
  results: ArenaModelResult[];
  blind_votes: Record<string, string>;
  judge_verdict: ArenaJudgeVerdict | null;
  tasks_fingerprint?: string;
  ollama_base?: string;
  system_context?: ArenaSystemContext | null;
  fresh_models_count?: number;
  reused_models_count?: number;
  rubric_version?: string;
  /** C13-M03: Monotonic mutation counter incremented on every blind vote / judge verdict write. */
  mutation_revision?: number;
  created_at: string;
}

export interface ArenaSuiteInfo {
  id: string;
  label_pt: string;
  label_en?: string;
  description_pt: string;
  description_en?: string;
  task_count: number;
}

export interface SuggestedRival {
  id: string;
  name: string;
  size_gb: number;
  fit?: string;
  fit_label: string;
  tier: string;
  tagline: string;
  target_endpoint?: string;
}

export interface DetectedRepo {
  name: string;
  path: string;
}

export interface ArenaProgressState {
  running: boolean;
  run_id: string | null;
  suite: string;
  current_model: string | null;
  current_task_title: string | null;
  completed_steps: number;
  total_steps: number;
  percent: number;
  status_pt: string;
  status_en?: string;
  last_tps: number | null;
}

export interface ArenaOverview {
  installed_models: string[];
  active_model: string;
  available_architects: string[];
  detected_repos: DetectedRepo[];
  suggested_rivals: SuggestedRival[];
  suites: ArenaSuiteInfo[];
  tasks: ArenaTask[];
  progress: ArenaProgressState;
  runs: ArenaRunResult[];
  current_system_context?: ArenaSystemContext | null;
  tested_by_suite?: Record<string, string[]>;
  node_runtime_available?: boolean;
  rubric_version?: string;
  connected_cloud_models?: CloudBenchmarkTarget[];
  ollama_endpoint?: string;
  active_model_endpoint?: string;
  tested_targets_by_suite?: Record<string, string[]>;
}

export interface ArenaTargetSpec {
  kind: 'local' | 'cloud';
  model: string;
  endpoint?: string;
}

const REMOTE_TOKEN_KEY = 'equinox_remote_token';

export function getRemoteToken(): string | null {
  try {
    return localStorage.getItem(REMOTE_TOKEN_KEY);
  } catch {
    return null;
  }
}

export function setRemoteToken(token: string | null) {
  try {
    if (token) localStorage.setItem(REMOTE_TOKEN_KEY, token);
    else localStorage.removeItem(REMOTE_TOKEN_KEY);
  } catch {
    // ignore storage errors
  }
}

async function req<T>(path: string, init?: RequestInit): Promise<T> {
  const token = getRemoteToken();
  const headers: Record<string, string> = {
    'Content-Type': 'application/json',
    ...((init?.headers as Record<string, string>) ?? {}),
  };
  if (token && !headers.Authorization) {
    headers.Authorization = `Bearer ${token}`;
  }
  const resp = await fetch(path, {
    ...init,
    headers,
  });
  const text = await resp.text();
  let data: unknown = {};
  try {
    data = text ? JSON.parse(text) : {};
  } catch {
    data = { error: text };
  }
  if (!resp.ok) {
    if (resp.status === 401) {
      window.dispatchEvent(new CustomEvent('equinox:auth-required'));
    }
    const errMsg =
      typeof data === 'object' && data !== null && 'error' in data
        ? String((data as { error: unknown }).error)
        : `HTTP ${resp.status}`;
    throw new Error(errMsg);
  }
  return data as T;
}

export interface TelemetryConfigView {
  level: 'off' | 'benchmark' | 'beta_diagnostics';
  install_id: string;
  channel: string;
  endpoint: string;
  prompted_beta_consent: boolean;
  last_sent_at: string | null;
  last_error: string | null;
  pending_observations: number;
  total_sent_lifetime: number;
  has_last_sent_payload: boolean;
}

export interface TelemetryPreviewResponse {
  schema_version: string;
  level: string;
  install_id: string;
  endpoint: string;
  payload_bytes: number;
  pending_observations: number;
  frontier_rollups_count: number;
  includes_diagnostics: boolean;
  pii_audit_passed: boolean;
  total_sent_lifetime: number;
  payload: Record<string, unknown>;
}

export interface TelemetrySendResult {
  ok: boolean;
  observations_accepted: number;
  rollups_accepted: number;
  diagnostics_accepted: boolean;
  payload_bytes: number;
  sent_at: string;
  endpoint_used: string;
}

export const api = {
  overview: () => req<OverviewPayload>('/api/overview'),
  brainList: (params?: {
    q?: string;
    scope?: string;
    repo_key?: string;
    kind?: string;
    pinned?: boolean;
    limit?: number;
    offset?: number;
  }) => {
    const qs = new URLSearchParams();
    if (params?.q) qs.set('q', params.q);
    if (params?.scope) qs.set('scope', params.scope);
    if (params?.repo_key) qs.set('repo_key', params.repo_key);
    if (params?.kind) qs.set('kind', params.kind);
    if (params?.pinned) qs.set('pinned', 'true');
    if (params?.limit) qs.set('limit', String(params.limit));
    if (params?.offset) qs.set('offset', String(params.offset));
    return req<{
      items: MemoryItem[];
      total_all?: number;
      total_matching?: number;
      offset?: number;
      limit?: number;
      has_more?: boolean;
    }>(`/api/brain?${qs.toString()}`);
  },
  brainCreate: (body: {
    kind: string;
    scope: string;
    repo_key?: string;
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
  workOrdersList: (limit = 50, offset = 0) =>
    req<{ items: WorkOrder[]; total?: number; limit?: number; offset?: number; has_more?: boolean }>(
      `/api/work-orders?limit=${limit}&offset=${offset}`
    ),
  workOrderFullDiff: (id: string) =>
    req<{
      work_order_id: string;
      source: 'worktree' | 'stored' | string;
      full_diff: string;
      total_bytes: number;
      truncated_preview: boolean;
      complete: boolean;
      live_sha256: string | null;
      hash_matches: boolean | null;
    }>(`/api/work-orders/${id}/diff`),
  workOrderGet: (id: string) =>
    req<{ work_order: WorkOrder; steps: WorkOrderStep[]; diagnostics?: WorkOrderDiagnostics }>(`/api/work-orders/${id}`),
  workOrdersDiagnostics: (limit = 50) =>
    req<WorkOrdersDiagnosticsSummary>(`/api/work-orders/diagnostics?limit=${limit}`),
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
    req<{ imported: number; synced?: number; tasks: ScheduledTask[] }>('/api/tasks/import', {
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
      escalate_provider?: string | null;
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
  taskRuns: (id: string, limit = 20) =>
    req<{ runs: TaskRun[] }>(`/api/tasks/${encodeURIComponent(id)}/runs?limit=${limit}`),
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
  setupStartMagnitude: () =>
    req<{ ok: boolean; online?: boolean; message?: string; error?: string }>(
      '/api/setup/start-magnitude',
      { method: 'POST', body: '{}' }
    ),
  setupDualLane: (body: {
    primary_endpoint?: string;
    primary_model?: string;
    coder_model?: string;
    coder_endpoint?: string;
    coder_backend?: string;
    clear_coder_lane?: boolean;
    allow_remote_endpoint?: boolean;
  }) =>
    req<{
      ok: boolean;
      superseded?: boolean;
      instance_id?: string;
      activation_generation?: number;
      local_engine: LocalEngineConfig;
      status: EngineRuntimeStatus;
      dual_lane_active: boolean;
    }>('/api/setup/dual-lane', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  setupInstallQwen4: () =>
    req<InstallJobState>('/api/setup/install-qwen4', { method: 'POST', body: '{}' }),
  setupInstallModel: (model_id: string, opts?: { backend?: string; endpoint?: string }) =>
    req<InstallJobState>('/api/setup/install-model', {
      method: 'POST',
      body: JSON.stringify({
        model_id,
        ...(opts?.backend ? { backend: opts.backend } : {}),
        ...(opts?.endpoint ? { endpoint: opts.endpoint } : {}),
      }),
    }),
  setupUninstallModel: (model_id: string, backend?: string, endpoint?: string) =>
    req<{
      ok: boolean;
      removed: string;
      freed_gb: number;
      active_model: string;
      message: string;
    }>('/api/setup/uninstall-model', {
      method: 'POST',
      body: JSON.stringify({
        model_id,
        ...(backend ? { backend } : {}),
        ...(endpoint ? { endpoint } : {}),
      }),
    }),
  modelsRecommend: (
    use_case: 'for_you' | 'coding' | 'balanced' | 'fast' | 'reasoning' | 'gems' = 'for_you',
    refresh = false
  ) =>
    req<CatalogResponse>(
      `/api/models/recommend?use_case=${use_case}${refresh ? '&refresh=true' : ''}`
    ),
  profileAdvisor: () => req<ProfileAdvisorReport>('/api/profile/advisor'),
  updateUserProfile: (body: Partial<UserProfileConfig>) =>
    req<ProfileAdvisorReport>('/api/profile', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  modelsHfSearch: (q: string) =>
    req<{ gems: HfDiscoveredGem[] }>(`/api/models/hf-search?q=${encodeURIComponent(q)}`),
  modelsIntelConfig: (artificial_analysis_api_key: string) =>
    req<{ ok: boolean; aa_key_configured: boolean; message: string }>('/api/models/intel/config', {
      method: 'POST',
      body: JSON.stringify({ artificial_analysis_api_key }),
    }),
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
  updateLocalConfig: (cfg: LocalEngineConfigUpdate) =>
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
  handoffGet: (id: string) =>
    req<SessionHandoff>(`/api/handoffs/${encodeURIComponent(id)}`),
  handoffPreview: (body: {
    live_session_id?: string;
    source_provider?: string;
    target_provider?: string;
    project?: string;
    repo_path?: string;
    title?: string;
    objective?: string;
    completed_summary?: string;
    pending_next_steps?: string;
  }) =>
    req<{
      source_provider: string;
      target_provider: string;
      project: string;
      repo_path: string;
      git_branch: string | null;
      git_head: string | null;
      touched_files: string[];
      dirty_files_count?: number;
      resume_prompt: string;
    }>('/api/handoffs/preview', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  handoffCapture: (body: {
    live_session_id?: string;
    source_provider?: string;
    target_provider?: string;
    project?: string;
    repo_path?: string;
    title?: string;
    objective?: string;
    completed_summary?: string;
    pending_next_steps?: string;
    auto_wip_commit?: boolean;
  }) =>
    req<SessionHandoff>('/api/handoffs/capture', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  handoffComplete: (id: string) =>
    req<{ ok: boolean }>(`/api/handoffs/${id}/complete`, { method: 'POST', body: '{}' }),
  handoffClaim: (id: string, claimed_by: string) =>
    req<{ handoff: SessionHandoff; markdown: string }>(`/api/handoffs/${id}/claim`, {
      method: 'POST',
      body: JSON.stringify({ claimed_by }),
    }),
  handoffDelete: (id: string) =>
    req<{ ok: boolean }>(`/api/handoffs/${id}`, { method: 'DELETE' }),
  queueStatus: () => req<QueueStatus>('/api/queue/status'),
  queueConfig: (body: { max_concurrent_local_jobs?: number; min_free_ram_mb?: number }) =>
    req<{ ok: boolean; queue: QueueStatus }>('/api/queue/config', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  benchmarks: (days: 1 | 7 | 30 = 7, category = 'all') =>
    req<BenchmarkReport>(`/api/benchmarks?days=${days}&category=${encodeURIComponent(category)}`),
  contextDiet: () => req<ContextDietAudit>('/api/context-diet'),
  attentionRadar: () => req<AttentionRadar>('/api/attention-radar'),
  insightsOverview: () => req<InsightsOverviewPayload>('/api/insights'),
  insightsGenerate: (days: 1 | 7 | 30 = 7) =>
    req<FullInsightReport>('/api/insights/generate', {
      method: 'POST',
      body: JSON.stringify({ days }),
    }),
  insightsConfig: (body: {
    idle_insights_enabled?: boolean;
    idle_insights_min_idle_mins?: number;
    idle_insights_cooldown_hours?: number;
  }) =>
    req<{
      ok: boolean;
      idle_insights_enabled: boolean;
      idle_insights_min_idle_mins: number;
      idle_insights_cooldown_hours: number;
    }>('/api/insights/config', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  rulesList: () => req<{ rules: SsotRule[] }>('/api/rules'),
  ruleCreate: (body: { title: string; content: string; scope?: string; source?: string }) =>
    req<{ rule: SsotRule; sync?: { synced_files: string[]; active_rules_count: number; message: string } }>(
      '/api/rules',
      { method: 'POST', body: JSON.stringify(body) }
    ),
  ruleToggle: (id: string, enabled: boolean) =>
    req<{ ok: boolean }>(`/api/rules/${id}/toggle`, {
      method: 'PATCH',
      body: JSON.stringify({ enabled }),
    }),
  ruleDelete: (id: string) => req<{ ok: boolean }>(`/api/rules/${id}`, { method: 'DELETE' }),
  rulesSync: () =>
    req<{ ok: boolean; synced_files: string[]; active_rules_count: number; message: string }>(
      '/api/rules/sync',
      { method: 'POST', body: '{}' }
    ),
  workOrderAudit: (id: string, reviewer: 'local' | 'claude' | 'codex' | 'gemini' = 'local') =>
    req<DiffAuditReport>(`/api/work-orders/${id}/audit`, {
      method: 'POST',
      body: JSON.stringify({ reviewer }),
    }),
  workOrderCreateWithEngine: (body: {
    title: string;
    spec: string;
    repo_path: string;
    verify_cmd?: string;
    target_engine?: 'local' | 'codex' | 'gemini' | 'claude';
  }) =>
    req<WorkOrder>('/api/work-orders', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  // Equinox v3.0 APIs
  filterStats: () => req<FilterStats>('/api/filter/stats'),
  filterPreview: (command: string, cwd?: string) =>
    req<FilterExecution>('/api/filter/preview', {
      method: 'POST',
      body: JSON.stringify({ command, cwd }),
    }),
  filterConfig: (enabled: boolean) =>
    req<{ ok: boolean; cli_filter_enabled: boolean }>('/api/filter/config', {
      method: 'POST',
      body: JSON.stringify({ enabled }),
    }),
  mcpGateway: () => req<GatewayOverview>('/api/mcp-gateway'),
  mcpGatewayScan: () => req<GatewayOverview>('/api/mcp-gateway/scan', { method: 'POST', body: '{}' }),
  mcpGatewayIndex: (id: string) =>
    req<{ ok: boolean; tool_count: number }>(`/api/mcp-gateway/index/${encodeURIComponent(id)}`, {
      method: 'POST',
      body: '{}',
    }),
  mcpGatewayAbsorb: (provider: string, server_names?: string[]) =>
    req<{ provider: string; absorbed_names: string[]; est_turn0_tokens_freed: number; message: string }>(
      '/api/mcp-gateway/absorb',
      { method: 'POST', body: JSON.stringify({ provider, server_names }) }
    ),
  mcpGatewayRestore: (provider: string) =>
    req<{ provider: string; restored_names: string[]; message: string }>(
      '/api/mcp-gateway/restore',
      { method: 'POST', body: JSON.stringify({ provider }) }
    ),
  quotaRadar: () => req<QuotaRadarReport>('/api/quota-radar'),
  sessionWaterfall: (provider: string, session_id: string) =>
    req<SessionWaterfallReport>(
      `/api/insights/session-waterfall?provider=${encodeURIComponent(provider)}&session_id=${encodeURIComponent(session_id)}`
    ),
  kaizenDashboard: () => req<KaizenDashboard>('/api/kaizen'),
  kaizenCreateExperiment: (body: {
    title: string;
    kind?: string;
    hypothesis: string;
    rule_content?: string;
    rule_scope?: string;
  }) =>
    req<KaizenExperiment>('/api/kaizen/experiments', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  kaizenEvaluate: () =>
    req<{ experiments: KaizenExperiment[] }>('/api/kaizen/experiments/evaluate', {
      method: 'POST',
      body: '{}',
    }),
  kaizenRevert: (id: string) =>
    req<KaizenExperiment>(`/api/kaizen/experiments/${id}/revert`, { method: 'POST', body: '{}' }),
  kaizenDistillCorrections: () =>
    req<DistillCorrectionsResponse>('/api/kaizen/distill-corrections', {
      method: 'POST',
      body: '{}',
    }),
  kaizenBrainHygiene: () =>
    req<{ message: string; duplicates_removed: number; stale_archived: number }>(
      '/api/kaizen/brain-hygiene',
      { method: 'POST', body: '{}' }
    ),
  autoresearchRun: () =>
    req<AutoResearchResult>('/api/kaizen/autoresearch/run', { method: 'POST', body: '{}' }),
  orchestratorOverview: () => req<OrchestratorOverview>('/api/orchestrator/overview'),
  orchestratorTopology: () => req<LiveTopologySnapshot>('/api/orchestrator/topology'),
  orchestratorLeaseAcquire: (body: {
    repo_path: string;
    files: string[];
    literal_files?: string[];
    holder_provider: string;
    reason?: string;
    ttl_mins?: number;
  }) =>
    req<{
      acquired: AgentFileLease[];
      conflicts: Array<{
        requested_file: string;
        held_by_provider: string;
        held_by_session?: string;
        existing_pattern?: string;
        reason: string;
        expires_at?: string;
      }>;
      rejected?: string[];
    }>(
      '/api/orchestrator/leases',
      { method: 'POST', body: JSON.stringify(body) }
    ),
  orchestratorLeaseRelease: (id: string) =>
    req<{ ok: boolean }>(`/api/orchestrator/leases/${id}`, { method: 'DELETE' }),
  orchestratorMessageSend: (body: {
    from_provider: string;
    to_provider: string;
    project?: string;
    subject: string;
    body: string;
    kind?: 'note' | 'coordination' | 'handoff';
  }) =>
    req<AgentMessage>('/api/orchestrator/messages', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  orchestratorMessageAck: (id: string, expectedGeneration?: number) =>
    req<{ ok: boolean }>(`/api/orchestrator/messages/${id}`, {
      method: 'PATCH',
      body: JSON.stringify(
        expectedGeneration !== undefined
          ? { status: 'ack', expected_generation: expectedGeneration }
          : { status: 'ack' }
      ),
    }),
  orchestratorMissionPlan: (body: { title: string; objective: string; repo_path: string }) =>
    req<MissionWithNodes>('/api/orchestrator/missions/plan', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  orchestratorMissionDispatch: (id: string) =>
    req<{ dispatched: MissionNode[] }>(`/api/orchestrator/missions/${id}/dispatch`, {
      method: 'POST',
      body: '{}',
    }),
  orchestratorMissionDelete: (id: string) =>
    req<{ ok: boolean }>(`/api/orchestrator/missions/${id}`, { method: 'DELETE' }),
  // v4.0 Studio: Ombro, Partituras, Connected .md Notes & Remote PWA
  ombroGet: () => req<OmbroSnapshot>('/api/ombro'),
  ombroRefreshGpu: () => req<OmbroSnapshot>('/api/ombro/refresh', { method: 'POST', body: '{}' }),
  templatesList: () => req<{ items: MissionTemplate[] }>('/api/orchestrator/templates'),
  templateSave: (body: {
    name: string;
    description: string;
    category?: string;
    steps: MissionTemplateStep[];
  }) => req<MissionTemplate>('/api/orchestrator/templates', { method: 'POST', body: JSON.stringify(body) }),
  templateLaunch: (id: string, body: { repo_path: string; goal: string; title?: string }) =>
    req<MissionWithNodes>(`/api/orchestrator/templates/${id}/launch`, {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  templateDelete: (id: string) =>
    req<{ ok: boolean }>(`/api/orchestrator/templates/${id}`, { method: 'DELETE' }),
  notesList: (repo_path?: string) => {
    const qs = repo_path ? `?repo_path=${encodeURIComponent(repo_path)}` : '';
    return req<{ items: ProjectNote[] }>(`/api/orchestrator/notes${qs}`);
  },
  noteSave: (body: { repo_path?: string; name: string; content: string }) =>
    req<ProjectNote>('/api/orchestrator/notes', { method: 'POST', body: JSON.stringify(body) }),
  noteDelete: (name: string, repo_path?: string) => {
    const qs = repo_path ? `?repo_path=${encodeURIComponent(repo_path)}` : '';
    return req<{ ok: boolean }>(`/api/orchestrator/notes/${encodeURIComponent(name)}${qs}`, {
      method: 'DELETE',
    });
  },
  remoteStatus: () => req<RemoteStatus>('/api/remote/status'),
  remoteConfig: (body: { enabled?: boolean; ombro_notifications?: boolean }) =>
    req<RemoteStatus>('/api/remote/config', { method: 'POST', body: JSON.stringify(body) }),
  remoteRotate: () => req<RemoteStatus>('/api/remote/rotate', { method: 'POST', body: '{}' }),
  telemetryConfig: () => req<TelemetryConfigView>('/api/telemetry/config'),
  telemetryUpdateConfig: (body: {
    level?: 'off' | 'benchmark' | 'beta_diagnostics';
    prompted_beta_consent?: boolean;
    rotate_install_id?: boolean;
    channel?: string;
  }) =>
    req<TelemetryConfigView>('/api/telemetry/config', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  telemetryPreview: (includeDiagnostics?: boolean) =>
    req<TelemetryPreviewResponse>(
      `/api/telemetry/preview${
        includeDiagnostics === undefined ? '' : `?include_diagnostics=${includeDiagnostics ? 1 : 0}`
      }`
    ),
  telemetryLastSent: () =>
    req<{ exists: boolean; payload_bytes?: number; payload: Record<string, unknown> | null }>(
      '/api/telemetry/last-sent'
    ),
  telemetrySendNow: (body?: { include_diagnostics?: boolean; manual_bundle?: boolean }) =>
    req<TelemetrySendResult>('/api/telemetry/send-now', {
      method: 'POST',
      body: JSON.stringify(body ?? {}),
    }),
  remotePair: (pin: string) =>
    req<{ ok: boolean; token: string }>('/api/remote/pair', {
      method: 'POST',
      body: JSON.stringify({ pin }),
    }),
  // v5.0 Maestro: Project-First Agora, Modo Direto (Caveman), CodeMap, Wiki/Auto-Mem & Review Cards
  agoraGet: () => req<AgoraSnapshot>('/api/agora'),
  agoraSummarize: () => req<AgoraSnapshot>('/api/agora/summarize', { method: 'POST', body: '{}' }),
  setupTerseMode: (mode: 'off' | 'direct' | 'ultra') =>
    req<{ ok: boolean; terse_mode: string; message: string }>('/api/setup/terse-mode', {
      method: 'POST',
      body: JSON.stringify({ mode }),
    }),
  codemapBuild: (repo_path: string) =>
    req<CodeMapSummary>('/api/codemap/build', {
      method: 'POST',
      body: JSON.stringify({ repo_path }),
    }),
  codemapSearch: (repo_path: string, q: string) =>
    req<{ symbols: CodeSymbol[] }>(
      `/api/codemap/search?repo_path=${encodeURIComponent(repo_path)}&q=${encodeURIComponent(q)}`
    ),
  wikiList: (repo_path: string) =>
    req<{ pages: WikiPage[] }>(`/api/wiki?repo_path=${encodeURIComponent(repo_path)}`),
  wikiCompile: (repo_path: string, use_gpu = true) =>
    req<{ project: string; wiki_dir: string; pages_written: string[]; used_local_gpu: boolean; message: string }>(
      '/api/wiki/compile',
      { method: 'POST', body: JSON.stringify({ repo_path, use_gpu }) }
    ),
  wikiAutoMem: () =>
    req<{ sessions_scanned: number; sessions_ingested: number; memories_created: number; used_local_gpu: boolean }>(
      '/api/wiki/auto-mem',
      { method: 'POST', body: '{}' }
    ),
  reviewsList: (project?: string) => {
    const qs = project ? `?project=${encodeURIComponent(project)}` : '';
    return req<{ items: ReviewCard[] }>(`/api/reviews${qs}`);
  },
  reviewGenerate: (body: {
    repo_path: string;
    project?: string;
    work_order_id?: string;
    reviewer_engine?: 'local' | 'codex' | 'claude' | 'gemini';
  }) =>
    req<ReviewCard>('/api/reviews/generate', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  reviewCouncil: (body: {
    repo_path: string;
    project?: string;
    author_provider?: string;
    work_order_id?: string;
    reviewers?: string[];
    notify_author?: boolean;
    local_only?: boolean;
  }) =>
    req<CouncilReviewResult>('/api/reviews/council', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  reviewApprove: (id: string) =>
    req<{ ok: boolean }>(`/api/reviews/${id}/approve`, { method: 'POST', body: '{}' }),
  reviewRequestFix: (id: string, body: { to_provider: string; note?: string }) =>
    req<AgentMessage>(`/api/reviews/${id}/request-fix`, {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  // v5.1: AI Economics & ROI Ledger ($)
  economics: (days = 30) => req<EconomicsReport>(`/api/economics?days=${days}`),
  economicsConfig: (body: {
    currency?: 'USD' | 'BRL';
    usd_to_brl?: number;
    claude_monthly_usd?: number;
    codex_monthly_usd?: number;
    gemini_monthly_usd?: number;
    electricity_kwh_usd?: number;
  }) =>
    req<{ ok: boolean; economics: Record<string, unknown> }>('/api/economics/config', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  // v5.8.0: Adaptive Economics, Resource Budget Envelope & Staggered Weekly Quota Coordinator
  adaptiveDashboard: () => req<AdaptiveDashboard>('/api/adaptive'),
  adaptiveUpdateBudget: (body: Partial<ResourceBudgetConfig>) =>
    req<ResourceBudgetConfig>('/api/adaptive/budget', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  adaptiveUpdateProfile: (body: {
    provider: string;
    local_model?: string;
    action: 'set_level' | 'probe_next' | 'reset_auto';
    level?: number;
  }) =>
    req<Record<string, unknown>>('/api/adaptive/profile', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  adaptiveUpdateWeekly: (body: {
    plan_bundle?: 'trio_20' | 'hybrid_140' | 'trio_200' | 'custom';
    claude_tier?: string;
    codex_tier?: string;
    gemini_tier?: string;
    claude_reset_weekday?: number;
    codex_reset_weekday?: number;
    gemini_reset_weekday?: number;
    claude_weekly_cap?: number;
    codex_weekly_cap?: number;
    gemini_weekly_cap?: number;
    claude_monthly_usd?: number;
    codex_monthly_usd?: number;
    gemini_monthly_usd?: number;
  }) =>
    req<WeeklyQuotaConfig>('/api/adaptive/weekly', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  adaptiveAskProvidersQuota: () =>
    req<{ ok: boolean; message: string; codex_synced?: unknown; asked_via_mcp?: string[] }>(
      '/api/adaptive/quota/ask',
      { method: 'POST', body: '{}' }
    ),
  adaptiveReportQuota: (body: {
    provider: string;
    weekly_used_pct?: number;
    remaining_pct?: number;
    reset_at?: string;
    reset_in_hours?: number;
    reset_weekday?: number;
    plan_tier?: string;
    source?: string;
    note?: string;
  }) =>
    req<{ ok: boolean; snapshot: Record<string, unknown> }>('/api/adaptive/quota/report', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  granularUsage: (days = 30) =>
    req<GranularUsageReport>(`/api/insights/granular?days=${days}`),
  // v5.9.0: Economia Ativa (Proactive Work Solicitation + Autonomous Shadow Copilot)
  activeEconomyStatus: () => req<ActiveEconomyStatus>('/api/active-economy'),
  // v5.14.0: Master Cross-Provider Orchestrator & Proactive Watchdog
  masterRelayStatus: () => req<MasterRelayStatus>('/api/orchestrator/master'),
  masterSpawnSession: (body: {
    target_provider: 'claude' | 'codex' | 'gemini' | 'local';
    requested_by?: string;
    model?: string;
    repo_path: string;
    project?: string;
    title: string;
    prompt: string;
    keep_listening?: boolean;
  }) =>
    req<SpawnedSession>('/api/orchestrator/sessions/spawn', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  masterToggleWatchdog: (auto_wake_enabled: boolean) =>
    req<MasterRelayStatus>('/api/orchestrator/watchdog', {
      method: 'POST',
      body: JSON.stringify({ auto_wake_enabled }),
    }),
  masterTriggerPatrol: () =>
    req<MasterRelayStatus>('/api/orchestrator/watchdog/patrol', {
      method: 'POST',
      body: '{}',
    }),
  activeEconomyConfig: (body: {
    enabled?: boolean;
    shadow_copilot_enabled?: boolean;
    idle_trigger_mins?: number;
    solicitation_cooldown_mins?: number;
    shadow_cooldown_mins?: number;
  }) =>
    req<Record<string, unknown>>('/api/active-economy/config', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  activeEconomyTrigger: (run_shadow = false) =>
    req<{ ok: boolean; code?: string; run_shadow?: boolean; message: string }>('/api/active-economy/trigger', {
      method: 'POST',
      body: JSON.stringify({ run_shadow }),
    }),
  // v5.3–v5.4: Background Warm-Cache Telemetry & Custom Local Benchmark Arena v2
  systemPerf: () => req<SystemPerfStats>('/api/system/perf'),
  arenaOverview: () => req<ArenaOverview>('/api/arena'),
  arenaUpsertTask: (body: {
    id?: string;
    suite?: string;
    title: string;
    category: string;
    prompt: string;
    must_contain?: string[];
    must_not_contain?: string[];
    require_json?: boolean;
    max_words?: number | null;
    weight?: number;
    enabled?: boolean;
    curated_by?: string;
  }) =>
    req<ArenaTask>('/api/arena/tasks', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  arenaDeleteTask: (id: string) =>
    req<{ ok: boolean }>(`/api/arena/tasks/${encodeURIComponent(id)}`, { method: 'DELETE' }),
  arenaGeneratePersonal: () =>
    req<{ ok: boolean; count: number; tasks: ArenaTask[]; message: string }>(
      '/api/arena/tasks/generate-personal',
      { method: 'POST', body: '{}' }
    ),
  arenaProfileSuite: (body: {
    role: string;
    stack: string;
    language: string;
    repo_path?: string | null;
    include_replay?: boolean;
  }) =>
    req<{ ok: boolean; count: number; tasks: ArenaTask[]; message: string }>(
      '/api/arena/tasks/profile',
      { method: 'POST', body: JSON.stringify(body) }
    ),
  arenaCoDesign: (body: {
    architect: string;
    repo_path?: string | null;
    omit_repo?: boolean;
    focus_note?: string | null;
    language?: string;
  }) =>
    req<{ ok: boolean; count: number; tasks: ArenaTask[]; message: string }>(
      '/api/arena/co-design',
      { method: 'POST', body: JSON.stringify(body) }
    ),
  arenaJudgeRun: (runId: string, judge_provider: string) =>
    req<ArenaRunResult>(`/api/arena/runs/${encodeURIComponent(runId)}/judge`, {
      method: 'POST',
      body: JSON.stringify({ judge_provider }),
    }),
  arenaBlindVote: (runId: string, task_id: string, winner_model: string) =>
    req<ArenaRunResult>(`/api/arena/runs/${encodeURIComponent(runId)}/vote`, {
      method: 'POST',
      body: JSON.stringify({ task_id, winner_model }),
    }),
  arenaRun: (body: {
    suite?: string;
    models?: string[];
    targets?: ArenaTargetSpec[];
    ollama_endpoint?: string;
    task_ids?: string[];
    skip_tested?: boolean;
  }) =>
    req<ArenaProgressState>('/api/arena/run', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  arenaCancel: () =>
    req<{ ok: boolean; cancelled: boolean }>('/api/arena/cancel', { method: 'POST', body: '{}' }),
  guardStatus: (repo_path: string) =>
    req<GuardHookStatus>(`/api/guard/status?repo_path=${encodeURIComponent(repo_path)}`),
  guardInstall: (repo_path: string) =>
    req<{ ok: boolean; message: string; status: GuardHookStatus }>('/api/guard/install', {
      method: 'POST',
      body: JSON.stringify({ repo_path }),
    }),
  guardUninstall: (repo_path: string) =>
    req<{ ok: boolean; message: string; status: GuardHookStatus }>('/api/guard/uninstall', {
      method: 'POST',
      body: JSON.stringify({ repo_path }),
    }),
  guardScan: (repo_path: string, staged_only = false) =>
    req<GuardReport>('/api/guard/scan', {
      method: 'POST',
      body: JSON.stringify({ repo_path, staged_only }),
    }),
};

export function fmtMoney(
  usd: number,
  currency: string = 'USD',
  usdToBrl: number = 5.8,
  opts?: { compact?: boolean; decimals?: number }
): string {
  const loc = getLocale();
  const isBrl = currency.toUpperCase() === 'BRL';
  const val = (Number.isFinite(usd) ? usd : 0) * (isBrl ? usdToBrl : 1);
  const sym = isBrl ? 'R$ ' : loc === 'en' ? '$' : 'US$ ';
  const abs = Math.abs(val);
  const sign = val < 0 ? '-' : '';
  if (opts?.compact && abs >= 1000) {
    return `${sign}${sym}${(abs / 1000).toFixed(1)}k`;
  }
  const decimals = opts?.decimals ?? (abs >= 100 ? 0 : 2);
  const numLocale = loc === 'en' ? 'en-US' : 'pt-BR';
  return `${sign}${sym}${abs.toLocaleString(numLocale, {
    minimumFractionDigits: decimals,
    maximumFractionDigits: decimals,
  })}`;
}

export function fmtTokens(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(2)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
  return String(n);
}

export function fmtCronHuman(cron: string, locale: 'pt' | 'en' = 'pt'): string {
  const en = locale === 'en';
  if (!cron || cron === 'manual') return en ? 'On demand' : 'Quando você pedir';
  const parts = cron.trim().split(/\s+/);
  if (parts.length !== 5) return cron;
  const [min, hour, dom, mon, dow] = parts;
  if (dom === '*' && mon === '*' && dow === '*') {
    if (min === '*' && hour === '*') {
      return en ? 'Every minute' : 'A cada minuto';
    }
    const minStep = min.match(/^\*\/(\d+)$/);
    if (minStep && hour === '*') {
      return en ? `Every ${minStep[1]} min` : `A cada ${minStep[1]} min`;
    }
    const hourStep = hour.match(/^\*\/(\d+)$/);
    if (hourStep && /^\d+$/.test(min)) {
      return en
        ? `Every ${hourStep[1]}h (:${min.padStart(2, '0')})`
        : `A cada ${hourStep[1]}h (min ${min.padStart(2, '0')})`;
    }
    if (/^\d+$/.test(hour) && /^\d+$/.test(min)) {
      return en
        ? `Daily at ${hour.padStart(2, '0')}:${min.padStart(2, '0')}`
        : `Todo dia às ${hour.padStart(2, '0')}:${min.padStart(2, '0')}`;
    }
    if (hour === '*' && /^\d+$/.test(min)) {
      return en
        ? `Hourly (minute ${min.padStart(2, '0')})`
        : `A cada hora (minuto ${min.padStart(2, '0')})`;
    }
  }
  if (dom === '*' && mon === '*' && /^\d+$/.test(hour) && /^\d+$/.test(min)) {
    const hhmm = `${hour.padStart(2, '0')}:${min.padStart(2, '0')}`;
    if (dow === '1-5') {
      return en ? `Weekdays at ${hhmm}` : `Seg–Sex às ${hhmm}`;
    }
    const dayNames = en
      ? ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat']
      : ['Dom', 'Seg', 'Ter', 'Qua', 'Qui', 'Sex', 'Sáb'];
    const dayTokens = dow.split(',').map((d) => d.trim());
    if (dayTokens.length > 0 && dayTokens.every((d) => /^[0-7]$/.test(d))) {
      const labels = dayTokens.map((d) => dayNames[Number(d) % 7]);
      return en ? `${labels.join(', ')} at ${hhmm}` : `${labels.join(', ')} às ${hhmm}`;
    }
  }
  return cron;
}

export function fmtModelName(raw: string | null | undefined): string {
  if (!raw) return getLocale() === 'en' ? 'None' : 'Nenhum';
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
  const loc = getLocale() === 'en' ? 'en-US' : 'pt-BR';
  return d.toLocaleTimeString(loc, { hour: '2-digit', minute: '2-digit' });
}
