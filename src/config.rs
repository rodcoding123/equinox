use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use sysinfo::{Pid, ProcessesToUpdate, System};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EquinoxConfig {
    pub server: ServerConfig,
    pub local_engine: LocalEngineConfig,
    pub routing: RoutingConfig,
    pub providers: ProvidersConfig,
    #[serde(default)]
    pub remote: RemoteConfig,
    #[serde(default)]
    pub economics: EconomicsConfig,
    #[serde(default)]
    pub model_intel: ModelIntelConfig,
    #[serde(default)]
    pub user_profile: UserProfileConfig,
    #[serde(default)]
    pub resource_budget: ResourceBudgetConfig,
    #[serde(default)]
    pub weekly_quota: WeeklyQuotaConfig,
    #[serde(default)]
    pub active_economy: ActiveEconomyConfig,
    #[serde(default)]
    pub telemetry: TelemetryConfig,
}

/// Glass-Box Opt-In Telemetry & Empirical Benchmark (`eqx-bench/v1` + `beta-diagnostics/v1`).
/// Strictly disabled (`level = "off"`) by default until the user explicitly opts in.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryConfig {
    /// "off" (default) | "benchmark" | "beta_diagnostics"
    #[serde(default = "default_telemetry_level")]
    pub level: String,
    /// Random anonymous install identifier (never derived from hardware/user/hostname; rotatable anytime)
    #[serde(default)]
    pub install_id: String,
    /// "beta" | "stable" | "source"
    #[serde(default = "default_telemetry_channel")]
    pub channel: String,
    /// Public ingestion base URL (HTTPS required for non-loopback; loopback allowed for local E2E tests)
    #[serde(default = "default_telemetry_endpoint")]
    pub endpoint: String,
    /// Tracks whether the one-time transparent Beta consent invite card has already been dismissed/acted on
    #[serde(default)]
    pub prompted_beta_consent: bool,
    #[serde(default)]
    pub last_sent_at: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
}

fn default_telemetry_level() -> String {
    "off".to_string()
}
fn default_telemetry_channel() -> String {
    "beta".to_string()
}
fn default_telemetry_endpoint() -> String {
    "https://equinox.outfight.studio".to_string()
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            level: default_telemetry_level(),
            install_id: String::new(),
            channel: default_telemetry_channel(),
            endpoint: default_telemetry_endpoint(),
            prompted_beta_consent: false,
            last_sent_at: None,
            last_error: None,
        }
    }
}

impl TelemetryConfig {
    pub fn normalized_level(&self) -> &'static str {
        match self.level.trim().to_ascii_lowercase().as_str() {
            "benchmark" => "benchmark",
            "beta_diagnostics" | "beta" | "full" => "beta_diagnostics",
            _ => "off",
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.normalized_level() != "off"
    }

    pub fn includes_diagnostics(&self) -> bool {
        self.normalized_level() == "beta_diagnostics"
    }

    pub fn ensure_install_id(&mut self) -> String {
        let trimmed = self.install_id.trim();
        if trimmed.len() >= 12
            && trimmed.len() <= 40
            && trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return trimmed.to_string();
        }
        self.rotate_install_id()
    }

    pub fn rotate_install_id(&mut self) -> String {
        let id = format!(
            "inst_{}",
            &uuid::Uuid::new_v4().simple().to_string()[..16]
        );
        self.install_id = id.clone();
        id
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveEconomyConfig {
    /// Master switch: when local GPU is idle while Claude/Codex/Gemini are working, proactively solicit work
    #[serde(default = "default_ae_true")]
    pub enabled: bool,
    /// Allow idle local GPU to run read-only Shadow Pre-Review & Test Blueprints on active repo `git diff` ($0, zero file conflict)
    #[serde(default = "default_ae_true")]
    pub shadow_copilot_enabled: bool,
    /// Minutes the local GPU must be idle before proactively asking active providers for work
    #[serde(default = "default_ae_idle_mins")]
    pub idle_trigger_mins: u64,
    /// Minimum minutes between proactive hook/inbox work solicitations per provider (prevents spam)
    #[serde(default = "default_ae_solicit_cd")]
    pub solicitation_cooldown_mins: u64,
    /// Minimum minutes between autonomous Shadow Copilot diff analyses per repository
    #[serde(default = "default_ae_shadow_cd")]
    pub shadow_cooldown_mins: u64,
}

fn default_ae_true() -> bool {
    true
}
fn default_ae_idle_mins() -> u64 {
    2
}
fn default_ae_solicit_cd() -> u64 {
    5
}
fn default_ae_shadow_cd() -> u64 {
    10
}

impl Default for ActiveEconomyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            shadow_copilot_enabled: true,
            idle_trigger_mins: default_ae_idle_mins(),
            solicitation_cooldown_mins: default_ae_solicit_cd(),
            shadow_cooldown_mins: default_ae_shadow_cd(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ReportedQuotaSnapshot {
    pub used_pct: f32,
    #[serde(default)]
    pub reset_at_iso: Option<String>,
    pub reported_at: String,
    /// "codex_telemetry" | "mcp_report" | "user_calibrated"
    pub source: String,
    #[serde(default)]
    pub plan_type: Option<String>,
    #[serde(default)]
    pub api_usd_at_report: f64,
    #[serde(default)]
    pub calibrated_weekly_api_usd: Option<f64>,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WeeklyQuotaConfig {
    /// "trio_200" | "trio_20" | "hybrid_140" | "custom"
    #[serde(default = "default_weekly_bundle")]
    pub plan_bundle: String,
    /// Per-provider tier id: claude_free|claude_pro|claude_max_5x|claude_max_20x, codex_free|codex_plus|codex_pro, gemini_free|gemini_pro|gemini_ultra
    #[serde(default = "default_claude_tier")]
    pub claude_tier: String,
    #[serde(default = "default_codex_tier")]
    pub codex_tier: String,
    #[serde(default = "default_gemini_tier")]
    pub gemini_tier: String,
    /// Weekly reset weekday: 0=Mon, 1=Tue, 2=Wed, 3=Thu, 4=Fri, 5=Sat, 6=Sun
    #[serde(default = "default_claude_reset_day")]
    pub claude_reset_weekday: u8,
    #[serde(default = "default_codex_reset_day")]
    pub codex_reset_weekday: u8,
    #[serde(default = "default_gemini_reset_day")]
    pub gemini_reset_weekday: u8,
    /// Legacy token caps (kept for backward compatibility)
    #[serde(default = "default_claude_weekly_cap")]
    pub claude_weekly_cap: u64,
    #[serde(default = "default_codex_weekly_cap")]
    pub codex_weekly_cap: u64,
    #[serde(default = "default_gemini_weekly_cap")]
    pub gemini_weekly_cap: u64,
    /// Live MCP-reported or user-calibrated quota snapshots per provider ("claude"|"codex"|"gemini")
    #[serde(default)]
    pub reported: std::collections::HashMap<String, ReportedQuotaSnapshot>,
    /// H17-04: Monotonic per-provider revision incremented on EVERY mutation to tier, price,
    /// reset weekday, weekly cap, or reported quota snapshot (detects concurrent edits even when
    /// `reported_at` is unchanged!).
    #[serde(default)]
    pub provider_revisions: std::collections::HashMap<String, u64>,
}

fn default_weekly_bundle() -> String {
    "trio_200".to_string()
}
fn default_claude_tier() -> String {
    "claude_max_20x".to_string()
}
fn default_codex_tier() -> String {
    "codex_pro".to_string()
}
fn default_gemini_tier() -> String {
    "gemini_ultra".to_string()
}
fn default_claude_reset_day() -> u8 {
    0 // Monday
}
fn default_codex_reset_day() -> u8 {
    2 // Wednesday
}
fn default_gemini_reset_day() -> u8 {
    4 // Friday
}
fn default_claude_weekly_cap() -> u64 {
    60_000_000
}
fn default_codex_weekly_cap() -> u64 {
    120_000_000
}
fn default_gemini_weekly_cap() -> u64 {
    250_000_000
}

impl Default for WeeklyQuotaConfig {
    fn default() -> Self {
        Self {
            plan_bundle: default_weekly_bundle(),
            claude_tier: default_claude_tier(),
            codex_tier: default_codex_tier(),
            gemini_tier: default_gemini_tier(),
            claude_reset_weekday: default_claude_reset_day(),
            codex_reset_weekday: default_codex_reset_day(),
            gemini_reset_weekday: default_gemini_reset_day(),
            claude_weekly_cap: default_claude_weekly_cap(),
            codex_weekly_cap: default_codex_weekly_cap(),
            gemini_weekly_cap: default_gemini_weekly_cap(),
            reported: std::collections::HashMap::new(),
            provider_revisions: std::collections::HashMap::new(),
        }
    }
}

impl WeeklyQuotaConfig {
    pub fn provider_revision(&self, provider: &str) -> u64 {
        self.provider_revisions.get(provider).copied().unwrap_or(0)
    }

    pub fn bump_provider_revision(&mut self, provider: &str) -> u64 {
        let entry = self
            .provider_revisions
            .entry(provider.to_string())
            .or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }

    pub fn clear_reported_reset(&mut self, provider: &str) {
        if let Some(snap) = self.reported.get_mut(provider) {
            snap.reset_at_iso = None;
        }
        self.bump_provider_revision(provider);
    }

    pub fn clear_reported_calibration(&mut self, provider: &str) {
        if let Some(snap) = self.reported.get_mut(provider) {
            snap.calibrated_weekly_api_usd = None;
        }
        self.bump_provider_revision(provider);
    }

    pub fn apply_bundle(&mut self, bundle: &str, econ: &mut EconomicsConfig) {
        match bundle.trim().to_ascii_lowercase().as_str() {
            "trio_20" | "smart_20" | "entry" => {
                self.plan_bundle = "trio_20".to_string();
                self.apply_provider_tier("claude", "claude_pro", econ);
                self.apply_provider_tier("codex", "codex_plus", econ);
                self.apply_provider_tier("gemini", "gemini_pro", econ);
            }
            "hybrid_140" | "smart_140" => {
                self.plan_bundle = "hybrid_140".to_string();
                self.apply_provider_tier("claude", "claude_max_5x", econ);
                self.apply_provider_tier("codex", "codex_plus", econ);
                self.apply_provider_tier("gemini", "gemini_pro", econ);
            }
            "trio_200" | "ultra" | "max" => {
                self.plan_bundle = "trio_200".to_string();
                self.apply_provider_tier("claude", "claude_max_20x", econ);
                self.apply_provider_tier("codex", "codex_pro", econ);
                self.apply_provider_tier("gemini", "gemini_ultra", econ);
            }
            _ => {
                self.plan_bundle = "custom".to_string();
            }
        }
    }

    pub fn apply_provider_tier(&mut self, provider: &str, tier_id: &str, econ: &mut EconomicsConfig) {
        let prev_tier = match provider {
            "claude" => self.claude_tier.clone(),
            "codex" => self.codex_tier.clone(),
            _ => self.gemini_tier.clone(),
        };
        let prev_price = match provider {
            "claude" => econ.claude_monthly_usd,
            "codex" => econ.codex_monthly_usd,
            _ => econ.gemini_monthly_usd,
        };
        match provider {
            "claude" => {
                self.claude_tier = tier_id.to_string();
                econ.claude_monthly_usd = match tier_id {
                    "claude_free" => 0.0,
                    "claude_pro" => 20.0,
                    "claude_max_5x" => 100.0,
                    "claude_max_20x" => 200.0,
                    _ => econ.claude_monthly_usd,
                };
            }
            "codex" => {
                self.codex_tier = tier_id.to_string();
                econ.codex_monthly_usd = match tier_id {
                    "codex_free" => 0.0,
                    "codex_plus" => 20.0,
                    "codex_pro" => 200.0,
                    _ => econ.codex_monthly_usd,
                };
            }
            _ => {
                self.gemini_tier = tier_id.to_string();
                econ.gemini_monthly_usd = match tier_id {
                    "gemini_free" => 0.0,
                    "gemini_pro" => 20.0,
                    "gemini_ultra" => 200.0,
                    "gemini_ultra_250" => 250.0,
                    _ => econ.gemini_monthly_usd,
                };
            }
        }
        let new_price = match provider {
            "claude" => econ.claude_monthly_usd,
            "codex" => econ.codex_monthly_usd,
            _ => econ.gemini_monthly_usd,
        };
        // M14-06 + H17-04: Switching plan tier or price invalidates stale empirical dollar capacity
        // and bumps the provider revision so concurrent quota scans cannot restore stale state.
        if prev_tier != tier_id || usd_cents(prev_price) != usd_cents(new_price) {
            if let Some(rep) = self.reported.get_mut(provider) {
                rep.calibrated_weekly_api_usd = None;
            }
            self.bump_provider_revision(provider);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceBudgetConfig {
    /// "gentle" | "balanced" | "turbo" | "custom"
    #[serde(default = "default_budget_preset")]
    pub preset: String,
    /// Master switch for Adaptive Offload Frontier (gradual per-provider L0..L4 escalation)
    #[serde(default = "default_budget_true")]
    pub adaptive_enabled: bool,
    /// Minimum free system RAM (GB) reserved for OS/IDEs/browsers before escalating local work
    #[serde(default = "default_budget_min_free_ram_gb")]
    pub min_free_ram_gb: f32,
    /// Maximum GPU VRAM utilization % allowed before pausing escalation
    #[serde(default = "default_budget_max_vram_pct")]
    pub max_vram_pct: u8,
    /// Maximum CPU load % allowed before pausing escalation
    #[serde(default = "default_budget_max_cpu_pct")]
    pub max_cpu_pct: u8,
    /// Maximum external GPU compute utilization % allowed before pausing escalation
    #[serde(default = "default_budget_max_gpu_util_pct")]
    pub max_gpu_util_pct: u8,
    /// Hard upper autonomy level cap (0..=4) across all providers
    #[serde(default = "default_budget_max_level_cap")]
    pub max_level_cap: u8,
    /// Allow Equinox to suggest +1 level probes when GPU queue is idle and ROI is positive
    #[serde(default = "default_budget_true")]
    pub allow_probe_when_idle: bool,
}

fn default_budget_preset() -> String {
    "balanced".to_string()
}
fn default_budget_true() -> bool {
    true
}
fn default_budget_min_free_ram_gb() -> f32 {
    6.0
}
fn default_budget_max_vram_pct() -> u8 {
    80
}
fn default_budget_max_cpu_pct() -> u8 {
    75
}
fn default_budget_max_gpu_util_pct() -> u8 {
    70
}
fn default_budget_max_level_cap() -> u8 {
    4
}

impl Default for ResourceBudgetConfig {
    fn default() -> Self {
        Self {
            preset: default_budget_preset(),
            adaptive_enabled: true,
            min_free_ram_gb: default_budget_min_free_ram_gb(),
            max_vram_pct: default_budget_max_vram_pct(),
            max_cpu_pct: default_budget_max_cpu_pct(),
            max_gpu_util_pct: default_budget_max_gpu_util_pct(),
            max_level_cap: default_budget_max_level_cap(),
            allow_probe_when_idle: true,
        }
    }
}

impl ResourceBudgetConfig {
    pub fn apply_preset(&mut self, preset: &str) {
        match preset.trim().to_ascii_lowercase().as_str() {
            "gentle" | "suave" => {
                self.preset = "gentle".to_string();
                self.min_free_ram_gb = 8.0;
                self.max_vram_pct = 65;
                self.max_cpu_pct = 60;
                self.max_gpu_util_pct = 50;
                self.max_level_cap = 2;
            }
            "turbo" | "max" => {
                self.preset = "turbo".to_string();
                self.min_free_ram_gb = 4.0;
                self.max_vram_pct = 92;
                self.max_cpu_pct = 88;
                self.max_gpu_util_pct = 85;
                self.max_level_cap = 4;
            }
            "balanced" | "equilibrado" => {
                self.preset = "balanced".to_string();
                self.min_free_ram_gb = 6.0;
                self.max_vram_pct = 80;
                self.max_cpu_pct = 75;
                self.max_gpu_util_pct = 70;
                self.max_level_cap = 4;
            }
            _ => {
                self.preset = "custom".to_string();
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserProfileConfig {
    /// "auto" | "fullstack" | "backend" | "gamedev" | "data_ai" | "mobile" | "product_writing"
    #[serde(default = "default_profile_role")]
    pub role: String,
    /// "balanced" | "speed_multitask" | "max_quality" | "long_context" | "privacy_offline"
    #[serde(default = "default_profile_priority")]
    pub priority: String,
    /// "pt" | "en" | "bilingual"
    #[serde(default = "default_profile_language")]
    pub language: String,
    /// "auto" | "light" | "heavy"
    #[serde(default = "default_profile_multitask")]
    pub multitask_load: String,
    /// Favorite stacks chosen by user (merged with auto-detected stacks)
    #[serde(default)]
    pub stacks: Vec<String>,
    /// Optional free-text focus note (e.g. "SaaS TypeScript + Supabase + jogos 3D")
    #[serde(default)]
    pub focus_note: String,
}

fn default_profile_role() -> String {
    "auto".to_string()
}

fn default_profile_priority() -> String {
    "balanced".to_string()
}

fn default_profile_language() -> String {
    "pt".to_string()
}

fn default_profile_multitask() -> String {
    "auto".to_string()
}

impl Default for UserProfileConfig {
    fn default() -> Self {
        Self {
            role: default_profile_role(),
            priority: default_profile_priority(),
            language: default_profile_language(),
            multitask_load: default_profile_multitask(),
            stacks: Vec::new(),
            focus_note: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ModelIntelConfig {
    /// Optional free API key from Artificial Analysis (https://artificialanalysis.ai) for live Intelligence/Coding indices
    #[serde(default)]
    pub artificial_analysis_api_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EconomicsConfig {
    /// Display currency: "USD" | "BRL"
    #[serde(default = "default_currency")]
    pub currency: String,
    #[serde(default = "default_usd_to_brl")]
    pub usd_to_brl: f64,
    #[serde(default = "default_claude_monthly_usd")]
    pub claude_monthly_usd: f64,
    #[serde(default = "default_codex_monthly_usd")]
    pub codex_monthly_usd: f64,
    #[serde(default = "default_gemini_monthly_usd")]
    pub gemini_monthly_usd: f64,
    #[serde(default = "default_electricity_kwh_usd")]
    pub electricity_kwh_usd: f64,
}

fn default_currency() -> String {
    "USD".to_string()
}

fn default_usd_to_brl() -> f64 {
    5.80
}

fn default_claude_monthly_usd() -> f64 {
    200.0
}

fn default_codex_monthly_usd() -> f64 {
    200.0
}

fn default_gemini_monthly_usd() -> f64 {
    20.0
}

fn default_electricity_kwh_usd() -> f64 {
    0.16
}

impl Default for EconomicsConfig {
    fn default() -> Self {
        Self {
            currency: default_currency(),
            usd_to_brl: default_usd_to_brl(),
            claude_monthly_usd: default_claude_monthly_usd(),
            codex_monthly_usd: default_codex_monthly_usd(),
            gemini_monthly_usd: default_gemini_monthly_usd(),
            electricity_kwh_usd: default_electricity_kwh_usd(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_remote_token")]
    pub token: String,
    #[serde(default = "default_remote_pin")]
    pub pin: String,
    #[serde(default = "default_ombro_notifications")]
    pub ombro_notifications: bool,
}

fn default_remote_token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn default_remote_pin() -> String {
    let bytes = uuid::Uuid::new_v4().into_bytes();
    let num = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) % 1_000_000;
    format!("{num:06}")
}

fn default_ombro_notifications() -> bool {
    true
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            token: default_remote_token(),
            pin: default_remote_pin(),
            ombro_notifications: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ModelPlacement {
    VramOnly,
    VramRam,
    VramRamNvme,
    #[default]
    Unknown,
}

impl ModelPlacement {
    pub fn label_pt(self) -> &'static str {
        match self {
            ModelPlacement::VramOnly => "100% VRAM",
            ModelPlacement::VramRam => "VRAM + RAM",
            ModelPlacement::VramRamNvme => "VRAM + RAM + NVMe",
            ModelPlacement::Unknown => "Misto / Desconhecido",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MagnitudeHardwareSnapshot {
    pub detected: bool,
    pub source: String,
    pub gpu_name: Option<String>,
    pub vram_total_mb: Option<u64>,
    pub ram_total_mb: Option<u64>,
    pub ram_budget_mb: Option<u64>,
    pub nvme_read_mb_s: Option<u64>,
    pub tier_summary: String,
    pub probed_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalEngineConfig {
    /// "auto" | "external" | "managed_llama_server"
    pub mode: String,
    pub endpoint: String,
    pub model: String,
    /// M-06: Explicit primary backend identity (`"ollama" | "magnitude" | "llama-server" | "lm-studio" | "custom"`)
    /// so custom-port Ollama/Magnitude primaries keep native dispatch & GPU residency tracking!
    #[serde(default)]
    pub primary_backend: Option<String>,
    /// Optional dedicated heavier local coding model for Work Orders (`equinox_offload_task`),
    /// while `model` stays fast & resident for context compression, Shadow Copilot, and triage.
    #[serde(default)]
    pub coder_model: Option<String>,
    /// P1 Dual-Lane: Optional dedicated endpoint for the coder lane (e.g. `http://127.0.0.1:10100/inference/v1`
    /// for Magnitude MoE while `endpoint` stays on fast VRAM Ollama `:11434/v1`).
    #[serde(default)]
    pub coder_endpoint: Option<String>,
    /// P1 Dual-Lane: Optional backend hint for coder lane (`"ollama" | "magnitude" | "llama-server" | "lm-studio" | "custom"`).
    #[serde(default)]
    pub coder_backend: Option<String>,
    pub api_key: Option<String>,
    /// H-01: Dedicated optional credential for `coder_endpoint` so primary `api_key` NEVER leaks across origins.
    #[serde(default)]
    pub coder_api_key: Option<String>,
    pub idle_unload_secs: u64,
    pub llama_server_bin: Option<String>,
    pub model_path: Option<String>,
    pub ple_path: Option<String>,
    pub ctx_size: u32,
    pub gpu_layers: i32,
    pub kv_cache_type: String,
    pub spec_mtp: bool,
    pub lazy_mode: String,
    pub extra_args: Vec<String>,
    /// C11-M01: Persisted monotonic configuration revision incremented on every `local_engine`
    /// mutation inside `mutate_locked`, enabling cross-process supersession detection (e.g. CLI onboarding)!
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub config_revision: u64,
    /// Opt-out flag to prevent Equinox from auto-provisioning/starting the bundled Magnitude engine.
    #[serde(default, skip_serializing_if = "is_false_bool")]
    pub disable_bundled_magnitude: bool,
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

fn is_false_bool(v: &bool) -> bool {
    !*v
}

/// L-01 + H-01: Dedicated public API response DTO for `LocalEngineConfig` that structurally omits
/// confidential `api_key` and `coder_api_key` fields so credentials can NEVER serialize into HTTP responses.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublicLocalEngineConfig {
    pub mode: String,
    pub endpoint: String,
    pub model: String,
    pub primary_backend: Option<String>,
    pub coder_model: Option<String>,
    pub coder_endpoint: Option<String>,
    pub coder_backend: Option<String>,
    pub idle_unload_secs: u64,
    pub llama_server_bin: Option<String>,
    pub model_path: Option<String>,
    pub ple_path: Option<String>,
    pub ctx_size: u32,
    pub gpu_layers: i32,
    pub kv_cache_type: String,
    pub spec_mtp: bool,
    pub lazy_mode: String,
    pub extra_args: Vec<String>,
    /// C11-M01: Persisted monotonic configuration revision incremented on every `local_engine`
    /// mutation inside `mutate_locked`, enabling cross-process supersession detection (e.g. CLI onboarding)!
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub config_revision: u64,
}

impl LocalEngineConfig {
    /// Canonical model name actually executing local coding Work Orders (`coder_model` when set,
    /// otherwise `self.model`), preventing AIMD/hook/economics misattribution between fast and coder lanes!
    pub fn coder_model_name(&self) -> &str {
        if let Some(ref cm) = self.coder_model {
            let trimmed = cm.trim();
            if !trimmed.is_empty() {
                return trimmed;
            }
        }
        self.model.trim()
    }

    /// H-01 + L-01: Returns a dedicated redacted DTO safe for HTTP API responses (structurally excludes `api_key` & `coder_api_key`).
    pub fn redacted_for_api(&self) -> PublicLocalEngineConfig {
        PublicLocalEngineConfig {
            mode: self.mode.clone(),
            endpoint: self.endpoint.clone(),
            model: self.model.clone(),
            primary_backend: self.primary_backend.clone(),
            coder_model: self.coder_model.clone(),
            coder_endpoint: self.coder_endpoint.clone(),
            coder_backend: self.coder_backend.clone(),
            idle_unload_secs: self.idle_unload_secs,
            llama_server_bin: self.llama_server_bin.clone(),
            model_path: self.model_path.clone(),
            ple_path: self.ple_path.clone(),
            ctx_size: self.ctx_size,
            gpu_layers: self.gpu_layers,
            kv_cache_type: self.kv_cache_type.clone(),
            spec_mtp: self.spec_mtp,
            lazy_mode: self.lazy_mode.clone(),
            extra_args: self.extra_args.clone(),
            config_revision: self.config_revision,
        }
    }

    /// Parses an HTTP(S) URL rejecting raw control characters (even at boundaries before trimming!),
    /// embedded whitespace, embedded credentials, queries, and fragments (`F-L03` + `C11-L01`).
    pub fn parse_http_endpoint_url(raw: &str) -> Result<reqwest::Url> {
        // C11-L01: Reject ALL Unicode control characters BEFORE `.trim()` so boundary NEL (`\u{0085}`)
        // and C0/C1 controls behave identically in Rust and JavaScript!
        if raw.chars().any(|c| c.is_control()) {
            return Err(anyhow!(
                "Endpoint inválido — contém caracteres de controle."
            ));
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("Endpoint vazio — informe uma URL `http://` ou `https://`."));
        }
        if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(anyhow!(
                "Endpoint inválido `{trimmed}` — contém espaços ou caracteres de controle."
            ));
        }
        let url = reqwest::Url::parse(trimmed)
            .map_err(|e| anyhow!("Endpoint inválido `{trimmed}`: {e}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(anyhow!(
                "Endpoint inválido `{trimmed}` — use apenas `http://` ou `https://`."
            ));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(anyhow!(
                "Endpoint inválido `{trimmed}` — credenciais embutidas na URL (userinfo) não são permitidas."
            ));
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(anyhow!(
                "Endpoint inválido `{trimmed}` — query strings e fragmentos não são permitidos."
            ));
        }
        if url.host().is_none() {
            return Err(anyhow!("Endpoint inválido `{trimmed}` — host ausente."));
        }
        Ok(url)
    }

    /// Returns `true` ONLY when `url` is an HTTP(S) loopback URL with no userinfo, query, or fragment.
    pub fn is_loopback_url(url: &reqwest::Url) -> bool {
        if !matches!(url.scheme(), "http" | "https") {
            return false;
        }
        if !url.username().is_empty() || url.password().is_some() {
            return false;
        }
        if url.query().is_some() || url.fragment().is_some() {
            return false;
        }
        let Some(host_raw) = url.host_str() else {
            return false;
        };
        if host_raw.eq_ignore_ascii_case("localhost") {
            return true;
        }
        let host_ip = host_raw
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host_raw);
        if let Ok(ip) = host_ip.parse::<std::net::IpAddr>() {
            return ip.is_loopback();
        }
        false
    }

    /// Canonical `(scheme, host, port)` origin tuple for credential isolation across endpoints.
    pub fn endpoint_origin(endpoint: &str) -> Option<(String, String, u16)> {
        let url = Self::parse_http_endpoint_url(endpoint).ok()?;
        let host = url.host_str()?.to_ascii_lowercase();
        let port = url.port_or_known_default()?;
        Some((url.scheme().to_ascii_lowercase(), host, port))
    }

    /// H-01 + H-07 + M-06: Strict URL validation + normalization for local presets and config updates.
    /// Non-loopback remote endpoints STRICTLY require `https://` (plaintext remote `http://` rejected)!
    pub fn parse_and_validate_endpoint(
        raw: &str,
        mode: &str,
        require_loopback: bool,
    ) -> Result<String> {
        let mut url = Self::parse_http_endpoint_url(raw)?;
        let is_loop = Self::is_loopback_url(&url);
        if require_loopback && !is_loop {
            return Err(anyhow!(
                "Endpoint `{}` não é loopback — presets locais aceitam apenas `127.0.0.1`, `[::1]` ou `localhost`.",
                raw.trim()
            ));
        }
        if !is_loop && !url.scheme().eq_ignore_ascii_case("https") {
            return Err(anyhow!(
                "Endpoint remoto `{}` exige `https://` — conexões remotas em `http://` puro não são permitidas.",
                raw.trim()
            ));
        }
        if mode != "managed_llama_server" {
            let port = url.port();
            let path_trimmed = url.path().trim_end_matches('/');
            if port == Some(11434) && path_trimmed.is_empty() {
                url.set_path("/v1");
            } else if port == Some(10100) {
                if path_trimmed.is_empty() || path_trimmed.eq_ignore_ascii_case("/inference") {
                    url.set_path("/inference/v1");
                }
            }
        }
        let s = url.as_str().trim_end_matches('/').to_string();
        Ok(s)
    }

    /// C2-M04: Returns `true` when `endpoint` canonically targets a Magnitude server:
    /// exact port `:10100`, OR exact path `/inference/v1` on a non-reserved port (never collides with
    /// Ollama `:11434`, llama-server `:8080`, or LM Studio `:1234`).
    pub fn is_magnitude_endpoint(endpoint: &str) -> bool {
        let Ok(url) = Self::parse_http_endpoint_url(endpoint) else {
            return false;
        };
        if url.port() == Some(10100) {
            return true;
        }
        if matches!(url.port(), Some(11434 | 8080 | 1234)) {
            return false;
        }
        let path_trimmed = url.path().trim_end_matches('/');
        path_trimmed.eq_ignore_ascii_case("/inference/v1")
    }

    pub fn is_ollama_endpoint(endpoint: &str) -> bool {
        Self::parse_http_endpoint_url(endpoint)
            .map(|u| u.port() == Some(11434))
            .unwrap_or(false)
    }

    pub fn is_llama_server_endpoint(endpoint: &str) -> bool {
        Self::parse_http_endpoint_url(endpoint)
            .map(|u| u.port() == Some(8080))
            .unwrap_or(false)
    }

    pub fn is_lm_studio_endpoint(endpoint: &str) -> bool {
        Self::parse_http_endpoint_url(endpoint)
            .map(|u| u.port() == Some(1234))
            .unwrap_or(false)
    }

    /// Default loopback OpenAI-compatible endpoint for known local backends.
    pub fn default_endpoint_for_backend(backend: &str) -> Option<&'static str> {
        match backend.trim().to_ascii_lowercase().as_str() {
            "magnitude" => Some("http://127.0.0.1:10100/inference/v1"),
            "ollama" => Some("http://127.0.0.1:11434/v1"),
            "llama-server" => Some("http://127.0.0.1:8080/v1"),
            "lm-studio" => Some("http://127.0.0.1:1234/v1"),
            _ => None,
        }
    }

    /// H-08: Canonical endpoint identity string — lowercases scheme & hostname, omits default port
    /// (80/443), trims trailing slash, and PRESERVES exact HTTP path case (`/Team/v1` != `/team/v1`)!
    pub fn canonical_endpoint_identity(raw: &str) -> Option<String> {
        let url = Self::parse_http_endpoint_url(raw).ok()?;
        let scheme = url.scheme().to_ascii_lowercase();
        let host = url.host_str()?.to_ascii_lowercase();
        let port = url.port_or_known_default()?;
        let default_port = if scheme == "https" { 443 } else { 80 };
        let path = url.path().trim_end_matches('/');
        if port == default_port {
            Some(format!("{scheme}://{host}{path}"))
        } else {
            Some(format!("{scheme}://{host}:{port}{path}"))
        }
    }

    /// H-08: Shared case-sensitive-path endpoint equality comparator used across discovery,
    /// readiness, dispatch, Dual-Lane detection, credential scoping, and AutoResearch!
    pub fn endpoints_equal(a: &str, b: &str) -> bool {
        match (
            Self::canonical_endpoint_identity(a),
            Self::canonical_endpoint_identity(b),
        ) {
            (Some(ca), Some(cb)) => ca == cb,
            _ => {
                let ta = a.trim().trim_end_matches('/');
                let tb = b.trim().trim_end_matches('/');
                !ta.is_empty() && ta == tb
            }
        }
    }

    /// H5 + F-H03: Derives the canonical native Ollama API base URL from an OpenAI-compatible
    /// endpoint URL by normalizing scheme/host/default-port and stripping AT MOST ONE trailing `/v1`
    /// segment (NEVER stripping `/api`!) while PRESERVING any case-sensitive gateway path prefix!
    /// Examples:
    /// - `http://127.0.0.1:18080/Team/api/v1` -> `http://127.0.0.1:18080/Team/api`
    /// - `http://127.0.0.1:18080/Team/v1`     -> `http://127.0.0.1:18080/Team`
    /// - `http://127.0.0.1:18080/v1`          -> `http://127.0.0.1:18080`
    /// - `http://127.0.0.1:11434`             -> `http://127.0.0.1:11434`
    pub fn ollama_native_api_base_from_endpoint(raw: &str) -> Option<String> {
        let url = Self::parse_http_endpoint_url(raw).ok()?;
        let scheme = url.scheme().to_ascii_lowercase();
        let host = url.host_str()?.to_ascii_lowercase();
        let port = url.port_or_known_default()?;
        let default_port = if scheme == "https" { 443 } else { 80 };
        let trimmed_path = url.path().trim_end_matches('/');
        let base_path = trimmed_path
            .strip_suffix("/v1")
            .unwrap_or(trimmed_path)
            .trim_end_matches('/');
        if port == default_port {
            Some(format!("{scheme}://{host}{base_path}"))
        } else {
            Some(format!("{scheme}://{host}:{port}{base_path}"))
        }
    }

    /// F-H03: Idempotently canonicalizes an ALREADY-RESOLVED native Ollama API base (normalizing
    /// scheme/host/default-port/trailing-slash WITHOUT stripping `/v1` or `/api`!) so repeated
    /// normalization across chat, ownership recording, and eviction NEVER shifts gateway prefixes!
    pub fn canonicalize_native_ollama_base(raw: &str) -> Option<String> {
        Self::canonical_endpoint_identity(raw)
    }

    /// M6 + C10-H02: Returns `true` EXCLUSIVELY for the exact canonical IPv4 default Ollama endpoint
    /// (`http://127.0.0.1:11434` / `http://127.0.0.1:11434/v1` with NO custom path prefix).
    /// Explicitly excludes `localhost` (which can resolve to `[::1]` or a distinct virtual host),
    /// secondary loopback aliases (`127.0.0.2`), IPv6 (`[::1]`), custom ports, and path-prefixed
    /// gateways (`/Team/v1`) so implicit IPv4 fallback/uninstall NEVER targets the wrong server!
    pub fn is_canonical_default_ipv4_ollama_endpoint(endpoint: &str) -> bool {
        matches!(
            Self::ollama_native_api_base_from_endpoint(endpoint).as_deref(),
            Some("http://127.0.0.1:11434")
        )
    }

    /// M-04 + L1: Single canonical `llama-server` executable resolver shared by `llm.rs`, `setup.rs`,
    /// and `hooks.rs` so readiness checks and managed startup NEVER disagree — enforces
    /// `is_launchable_file` (regular file + Unix exec bit) on BOTH explicit AND bundled paths!
    pub fn resolve_llama_server_bin(&self) -> Option<PathBuf> {
        let local_default_bin = EquinoxConfig::home_dir()
            .join("bin")
            .join(if cfg!(windows) {
                "llama-server.exe"
            } else {
                "llama-server"
            });
        if let Some(configured) = self
            .llama_server_bin
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !configured.eq_ignore_ascii_case("llama-server")
                && !configured.eq_ignore_ascii_case("llama-server.exe")
            {
                return which_binary(configured);
            }
        }
        if is_launchable_file(&local_default_bin) {
            return Some(local_default_bin);
        }
        which_binary("llama-server")
    }

    /// H-07: Validates persisted primary and coder endpoints (rejecting non-loopback plaintext
    /// `http://`, embedded userinfo, query/fragment, or malformed URLs loaded from disk TOML!).
    pub fn validate_persisted_endpoints(&self) -> Result<()> {
        if !self.endpoint.trim().is_empty() {
            Self::parse_and_validate_endpoint(&self.endpoint, &self.mode, false)
                .with_context(|| format!("local_engine.endpoint inválido (`{}`)", self.endpoint))?;
        }
        if let Some(ref cep) = self.coder_endpoint {
            if !cep.trim().is_empty() {
                Self::parse_and_validate_endpoint(cep, "external", false)
                    .with_context(|| format!("local_engine.coder_endpoint inválido (`{cep}`)"))?;
            }
        }
        Ok(())
    }

    /// C2-M04 + C2-M07: Single mutually exclusive canonical backend classification.
    /// Explicit known backend ports ALWAYS win over inherited `mode == "managed_llama_server"` so
    /// Ollama (`:11434`), Magnitude (`:10100`), and LM Studio (`:1234`) are never misclassified!
    pub fn backend_kind_for_endpoint(endpoint: &str, mode: &str) -> &'static str {
        if Self::is_magnitude_endpoint(endpoint) {
            "magnitude"
        } else if Self::is_ollama_endpoint(endpoint) {
            "ollama"
        } else if Self::is_lm_studio_endpoint(endpoint) {
            "lm-studio"
        } else if Self::is_llama_server_endpoint(endpoint) || mode == "managed_llama_server" {
            "llama-server"
        } else {
            "custom"
        }
    }

    /// Effective resolved origin of the coder lane (explicit `coder_endpoint` if set, otherwise
    /// preset default for `coder_backend`, otherwise inherited primary `endpoint`).
    #[allow(dead_code)]
    pub fn effective_coder_origin(&self) -> Option<(String, String, u16)> {
        let coder = self.for_coder_role();
        Self::endpoint_origin(&coder.endpoint)
    }

    /// H1 (residual H-08): Effective resolved canonical endpoint identity (including case-sensitive
    /// HTTP path!) of the coder lane — used for credential inheritance, preservation & invalidation!
    pub fn effective_coder_identity(&self) -> Option<String> {
        let coder = self.for_coder_role();
        Self::canonical_endpoint_identity(&coder.endpoint)
    }

    /// C2-H01 + H-01 + H1: Centralized primary-endpoint setter — normalizes endpoint and AUTOMATICALLY
    /// clears `api_key` whenever the canonical endpoint identity (origin OR case-sensitive path) changes
    /// AND clears `coder_api_key` whenever the coder lane implicitly inherits the primary endpoint!
    pub fn set_primary_endpoint(&mut self, new_endpoint: String, new_mode: Option<&str>) {
        self.set_primary_endpoint_with_backend(new_endpoint, new_mode, None);
    }

    /// M-06 + H-01 + H1: Path-and-origin-safe primary-endpoint setter persisting explicit `primary_backend`
    /// identity (e.g. `Some("ollama")` for a custom-port loopback Ollama daemon)!
    pub fn set_primary_endpoint_with_backend(
        &mut self,
        new_endpoint: String,
        new_mode: Option<&str>,
        new_backend: Option<&str>,
    ) {
        let prev_primary_id = Self::canonical_endpoint_identity(&self.endpoint);
        let prev_eff_coder_id = self.effective_coder_identity();
        let eff_mode = new_mode.unwrap_or(&self.mode).to_string();
        let norm = EquinoxConfig::normalize_local_endpoint(&new_endpoint, &eff_mode);
        let next_primary_id = Self::canonical_endpoint_identity(&norm);
        if next_primary_id != prev_primary_id {
            self.api_key = None;
        }
        self.endpoint = norm;
        if let Some(m) = new_mode {
            self.mode = m.to_string();
        }
        self.primary_backend = new_backend
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let inferred = Self::backend_kind_for_endpoint(&self.endpoint, &self.mode);
                if inferred == "custom" {
                    None
                } else {
                    Some(inferred.to_string())
                }
            });
        // H-01 + H1: If the coder lane inherits the primary endpoint, changing the primary identity
        // (origin OR case-sensitive path) also changes effective coder identity -> clear `coder_api_key`!
        let next_eff_coder_id = self.effective_coder_identity();
        if next_eff_coder_id != prev_eff_coder_id {
            self.coder_api_key = None;
        }
    }

    /// C2-H01 + H-01 + H1: Centralized coder-endpoint setter — compares EFFECTIVE canonical coder
    /// identity (origin + case-sensitive path) before & after!
    pub fn set_coder_endpoint(
        &mut self,
        new_endpoint: Option<String>,
        new_backend: Option<String>,
    ) {
        let prev_eff_id = self.effective_coder_identity();
        let norm_ep = new_endpoint
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(|s| EquinoxConfig::normalize_local_endpoint(&s, "external"));
        self.coder_endpoint = norm_ep;
        self.coder_backend = new_backend
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let next_eff_id = self.effective_coder_identity();
        if next_eff_id != prev_eff_id {
            self.coder_api_key = None;
        }
    }

    /// Clears the entire dedicated coder lane including any coder-scoped credential (`C2-H01`).
    pub fn clear_coder_lane(&mut self) {
        self.coder_model = None;
        self.coder_endpoint = None;
        self.coder_backend = None;
        self.coder_api_key = None;
    }

    /// Returns `true` when Dual-Lane routing is active (coder lane uses a distinct model, endpoint, or backend).
    pub fn is_dual_lane_active(&self) -> bool {
        let fast_model = self.model.trim();
        let coder_model = self.coder_model_name();
        let fast_ep = EquinoxConfig::normalize_local_endpoint(&self.endpoint, &self.mode);
        let coder = self.for_coder_role();
        let coder_ep = EquinoxConfig::normalize_local_endpoint(&coder.endpoint, &coder.mode);
        (!coder_model.is_empty() && !coder_model.eq_ignore_ascii_case(fast_model))
            || !Self::endpoints_equal(&coder_ep, &fast_ep)
    }

    /// P1 Dual-Lane: Returns a cloned config targeting `coder_model`, `coder_endpoint`, and
    /// `coder_backend` when configured (for Work Order code editing), isolating credentials strictly
    /// by canonical endpoint identity (origin + case-sensitive path) so primary `api_key` NEVER leaks
    /// to a different coder backend, origin, or sibling gateway path (`H-01` + `H1`).
    pub fn for_coder_role(&self) -> Self {
        let mut c = self.clone();
        let primary_ep_norm = EquinoxConfig::normalize_local_endpoint(&self.endpoint, &self.mode);
        let primary_id = Self::canonical_endpoint_identity(&primary_ep_norm);

        if let Some(ref cm) = self.coder_model {
            let trimmed = cm.trim();
            if !trimmed.is_empty() {
                c.model = trimmed.to_string();
            }
        }
        let backend_l = self
            .coder_backend
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        if let Some(ref cep) = self.coder_endpoint {
            let trimmed = cep.trim();
            if !trimmed.is_empty() {
                c.endpoint = EquinoxConfig::normalize_local_endpoint(trimmed, "external");
                if c.mode == "managed_llama_server" && !Self::is_llama_server_endpoint(&c.endpoint) {
                    c.mode = "external".to_string();
                }
            }
        } else if let Some(b) = backend_l.as_deref() {
            if let Some(default_ep) = Self::default_endpoint_for_backend(b) {
                c.endpoint = default_ep.to_string();
                if b == "magnitude" || b == "lm-studio" {
                    c.mode = "external".to_string();
                } else if b == "ollama" && c.mode == "managed_llama_server" {
                    c.mode = "auto".to_string();
                }
            }
        }
        if Self::is_magnitude_endpoint(&c.endpoint) && c.mode == "managed_llama_server" {
            c.mode = "external".to_string();
        }

        // M-06: Recompute `primary_backend` whenever the coder lane overrides backend or endpoint so
        // an Ollama primary NEVER contaminates an LM Studio / Magnitude / Custom coder lane (`/api/chat`)!
        let has_explicit_coder_ep = self
            .coder_endpoint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some();
        if let Some(ref b) = backend_l {
            c.primary_backend = if b == "custom" {
                None
            } else {
                Some(b.clone())
            };
        } else if has_explicit_coder_ep {
            let inferred = Self::backend_kind_for_endpoint(&c.endpoint, &c.mode);
            c.primary_backend = if inferred == "custom" {
                None
            } else {
                Some(inferred.to_string())
            };
        }

        // H-01 + H1 Canonical endpoint identity (origin + case-sensitive path) credential isolation:
        let coder_ep_norm = EquinoxConfig::normalize_local_endpoint(&c.endpoint, &c.mode);
        let coder_id = Self::canonical_endpoint_identity(&coder_ep_norm);
        if self
            .coder_api_key
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
        {
            c.api_key = self.coder_api_key.clone();
        } else if coder_id.is_some() && coder_id == primary_id {
            c.api_key = self.api_key.clone();
        } else {
            c.api_key = None;
        }
        c.coder_api_key = None;
        c
    }

    /// N-M02: Returns the trimmed non-empty bearer token active on this lane (`self` or `for_coder_role()`).
    pub fn effective_api_key(&self) -> Option<&str> {
        self.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutingConfig {
    pub default_worker_max_steps: usize,
    pub default_escalate_provider: String,
    pub auto_escalate_on_fail: bool,
    pub estimated_frontier_tokens_per_step: u64,
    /// "balanced" | "maximum" (controls how aggressively frontier AIs offload to the local GPU)
    #[serde(default = "default_offload_mode")]
    pub offload_mode: String,
    /// Bounded local worker concurrency (default 1 keeps 1 GPU job at full speed without OOM/thrashing)
    #[serde(default = "default_max_concurrent_local_jobs")]
    pub max_concurrent_local_jobs: usize,
    /// Minimum free system RAM (MiB) required before cold-launching a heavy local model
    #[serde(default = "default_min_free_ram_mb")]
    pub min_free_ram_mb: u64,
    /// When true, PreToolUse & SessionStart hooks actively redirect code/test edits to the local GPU
    #[serde(default = "default_enforce_hooks")]
    pub enforce_hooks: bool,
    /// When true, runs the free local GPU Idle Analyst when PC & GPU are idle
    #[serde(default = "default_idle_insights_enabled")]
    pub idle_insights_enabled: bool,
    /// Minutes of inactivity required before auto-running Idle Insights
    #[serde(default = "default_idle_insights_min_idle_mins")]
    pub idle_insights_min_idle_mins: u64,
    /// Minimum hours between automatic Idle Insights reports
    #[serde(default = "default_idle_insights_cooldown_hours")]
    pub idle_insights_cooldown_hours: u64,
    /// When true, RTK-style deterministic CLI token filtering wraps safe read/test/git commands in hooks
    #[serde(default = "default_cli_filter_enabled")]
    pub cli_filter_enabled: bool,
    /// When true, allows idle local GPU AutoResearch benchmark runs (max 1x / 72h when PC idle >= 20m)
    #[serde(default = "default_autoresearch_idle_enabled")]
    pub autoresearch_idle_enabled: bool,
    /// Output conciseness mode inspired by Caveman ("off" | "direct" | "ultra") — cuts 40-70% output tokens
    #[serde(default = "default_terse_mode")]
    pub terse_mode: String,
    /// When true, passive local-GPU Auto-Mem + Karpathy LLM Wiki compiles session lessons when PC is idle
    #[serde(default = "default_auto_wiki_enabled")]
    pub auto_wiki_enabled: bool,
    /// Estimated 5-hour billable token budget per provider for Quota Burn Velocity ETA radar
    #[serde(default = "default_five_hour_cap_claude")]
    pub five_hour_cap_claude: u64,
    #[serde(default = "default_five_hour_cap_codex")]
    pub five_hour_cap_codex: u64,
    #[serde(default = "default_five_hour_cap_gemini")]
    pub five_hour_cap_gemini: u64,
}

fn default_offload_mode() -> String {
    "balanced".to_string()
}

fn default_max_concurrent_local_jobs() -> usize {
    1
}

fn default_min_free_ram_mb() -> u64 {
    3072
}

fn default_enforce_hooks() -> bool {
    true
}

fn default_idle_insights_enabled() -> bool {
    true
}

fn default_idle_insights_min_idle_mins() -> u64 {
    10
}

fn default_idle_insights_cooldown_hours() -> u64 {
    6
}

fn default_cli_filter_enabled() -> bool {
    true
}

fn default_autoresearch_idle_enabled() -> bool {
    true
}

fn default_terse_mode() -> String {
    "direct".to_string()
}

fn default_auto_wiki_enabled() -> bool {
    true
}

fn default_five_hour_cap_claude() -> u64 {
    3_000_000
}

fn default_five_hour_cap_codex() -> u64 {
    3_500_000
}

fn default_five_hour_cap_gemini() -> u64 {
    45_000_000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvidersConfig {
    pub claude_bin: String,
    pub codex_bin: String,
    pub gemini_bin: String,
}

impl Default for EquinoxConfig {
    fn default() -> Self {
        Self {
            server: ServerConfig {
                host: "127.0.0.1".to_string(),
                port: 7420,
            },
            local_engine: LocalEngineConfig {
                mode: "auto".to_string(),
                endpoint: "http://127.0.0.1:8080/v1".to_string(),
                model: "Qwen4-35B-A3B-Fable-5-Coding-Distilled".to_string(),
                primary_backend: None,
                coder_model: None,
                coder_endpoint: None,
                coder_backend: None,
                api_key: None,
                coder_api_key: None,
                idle_unload_secs: 600,
                llama_server_bin: Some("llama-server".to_string()),
                model_path: None,
                ple_path: None,
                ctx_size: 32768,
                gpu_layers: 99,
                kv_cache_type: "q8_0".to_string(),
                spec_mtp: true,
                lazy_mode: "auto".to_string(),
                extra_args: vec![],
                config_revision: 0,
                disable_bundled_magnitude: false,
            },
            routing: RoutingConfig {
                default_worker_max_steps: 16,
                default_escalate_provider: "claude".to_string(),
                auto_escalate_on_fail: false,
                estimated_frontier_tokens_per_step: 4500,
                offload_mode: default_offload_mode(),
                max_concurrent_local_jobs: default_max_concurrent_local_jobs(),
                min_free_ram_mb: default_min_free_ram_mb(),
                enforce_hooks: default_enforce_hooks(),
                idle_insights_enabled: default_idle_insights_enabled(),
                idle_insights_min_idle_mins: default_idle_insights_min_idle_mins(),
                idle_insights_cooldown_hours: default_idle_insights_cooldown_hours(),
                cli_filter_enabled: default_cli_filter_enabled(),
                autoresearch_idle_enabled: default_autoresearch_idle_enabled(),
                terse_mode: default_terse_mode(),
                auto_wiki_enabled: default_auto_wiki_enabled(),
                five_hour_cap_claude: default_five_hour_cap_claude(),
                five_hour_cap_codex: default_five_hour_cap_codex(),
                five_hour_cap_gemini: default_five_hour_cap_gemini(),
            },
            providers: ProvidersConfig {
                claude_bin: "claude".to_string(),
                codex_bin: "codex".to_string(),
                gemini_bin: "gemini".to_string(),
            },
            remote: RemoteConfig::default(),
            economics: EconomicsConfig::default(),
            model_intel: ModelIntelConfig::default(),
            user_profile: UserProfileConfig::default(),
            resource_budget: ResourceBudgetConfig::default(),
            weekly_quota: WeeklyQuotaConfig::default(),
            active_economy: ActiveEconomyConfig::default(),
            telemetry: TelemetryConfig::default(),
        }
    }
}

impl EquinoxConfig {
    pub fn home_dir() -> PathBuf {
        if let Ok(custom) = std::env::var("EQUINOX_HOME") {
            if !custom.trim().is_empty() {
                return PathBuf::from(custom);
            }
        }
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".equinox")
    }

    pub fn config_path() -> PathBuf {
        if let Ok(custom) = std::env::var("EQUINOX_CONFIG_PATH") {
            if !custom.trim().is_empty() {
                return PathBuf::from(custom);
            }
        }
        Self::home_dir().join("config.toml")
    }

    pub fn db_path() -> PathBuf {
        Self::home_dir().join("equinox.db")
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read config {}", path.display()))?;
        let cfg: EquinoxConfig = toml::from_str(&raw)
            .with_context(|| format!("Invalid TOML in {}", path.display()))?;
        cfg.local_engine
            .validate_persisted_endpoints()
            .with_context(|| format!("Invalid local_engine endpoint in {}", path.display()))?;
        Ok(cfg)
    }

    pub fn load_or_init() -> Result<Self> {
        let dir = Self::home_dir();
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("Failed to create Equinox home dir {}", dir.display()))?;

        let path = Self::config_path();
        if path
            .try_exists()
            .with_context(|| format!("Failed checking config file {}", path.display()))?
        {
            return Self::load_from(&path);
        }
        with_config_file_lock(|| {
            if path
                .try_exists()
                .with_context(|| format!("Failed checking config file {}", path.display()))?
            {
                Self::load_from(&path)
            } else {
                let cfg = Self::default();
                cfg.save()?;
                Ok(cfg)
            }
        })
    }

    /// H18-03: Centralized interprocess reload -> modify -> atomic save transaction.
    /// C11-M01: Conditional transactional helper returning `Ok(None)` without writing disk when
    /// `mutate` detects a stale persisted `config_revision` (refreshing `*self` from disk!).
    pub fn try_mutate_locked<T, F>(&mut self, mutate: F) -> Result<Option<T>>
    where
        F: FnOnce(&mut EquinoxConfig) -> Result<Option<T>>,
    {
        if cfg!(test) {
            let mut candidate = self.clone();
            if let Some(val) = mutate(&mut candidate)? {
                candidate.save()?;
                *self = candidate;
                return Ok(Some(val));
            }
            return Ok(None);
        }
        let path = Self::config_path();
        Self::try_mutate_locked_at(self, &path, mutate)
    }

    /// C11-M01: Explicit-path conditional transactional helper used by production `try_mutate_locked`
    /// and cross-process CLI-vs-daemon config-revision regression tests!
    pub fn try_mutate_locked_at<T, F>(
        in_mem: &mut EquinoxConfig,
        path: &Path,
        mutate: F,
    ) -> Result<Option<T>>
    where
        F: FnOnce(&mut EquinoxConfig) -> Result<Option<T>>,
    {
        let lock_path = path.with_extension("toml.lock");
        with_file_lock(&lock_path, || {
            let exists = path
                .try_exists()
                .with_context(|| format!("Failed checking persisted config {}", path.display()))?;
            let mut candidate = if exists {
                Self::load_from(path).with_context(|| {
                    format!("Failed reloading persisted config {}", path.display())
                })?
            } else {
                in_mem.clone()
            };
            match mutate(&mut candidate)? {
                Some(val) => {
                    candidate.save_to(path)?;
                    *in_mem = candidate;
                    Ok(Some(val))
                }
                None => {
                    *in_mem = candidate;
                    Ok(None)
                }
            }
        })
    }

    /// Acquires the OS exclusive file lock (`LockFileEx` / `flock`), reloads the latest persisted
    /// config from disk (propagating reload errors instead of silently overwriting with stale
    /// memory!), executes `mutate(&mut candidate)`, atomically saves to disk, and commits `*self = candidate`.
    pub fn mutate_locked<T, F>(&mut self, mutate: F) -> Result<T>
    where
        F: FnOnce(&mut EquinoxConfig) -> Result<T>,
    {
        if cfg!(test) {
            let mut candidate = self.clone();
            let val = mutate(&mut candidate)?;
            candidate.save()?;
            *self = candidate;
            return Ok(val);
        }
        let path = Self::config_path();
        Self::mutate_locked_at(self, &path, mutate)
    }

    /// Explicit-path transactional helper (used by both production `mutate_locked` and competing-writer tests).
    pub fn mutate_locked_at<T, F>(in_mem: &mut EquinoxConfig, path: &Path, mutate: F) -> Result<T>
    where
        F: FnOnce(&mut EquinoxConfig) -> Result<T>,
    {
        let lock_path = path.with_extension("toml.lock");
        with_file_lock(&lock_path, || {
            let exists = path
                .try_exists()
                .with_context(|| format!("Failed checking persisted config {}", path.display()))?;
            let mut candidate = if exists {
                Self::load_from(path).with_context(|| {
                    format!("Failed reloading persisted config {}", path.display())
                })?
            } else {
                in_mem.clone()
            };
            let val = mutate(&mut candidate)?;
            candidate.save_to(path)?;
            *in_mem = candidate;
            Ok(val)
        })
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let content = toml::to_string_pretty(self)?;
        atomic_write_file(path, content.as_bytes())
            .with_context(|| format!("Failed to write config {}", path.display()))?;
        Ok(())
    }

    pub fn save(&self) -> Result<()> {
        // C15-01: Unit tests must NEVER mutate operational config files (even when EQUINOX_HOME
        // or EQUINOX_CONFIG_PATH is inherited from the caller's environment). Tests exercising
        // persistence must call `save_to(&explicit_temp_path)` directly.
        if cfg!(test) {
            return Ok(());
        }
        let path = Self::config_path();
        self.save_to(&path)
    }

    /// H-07: Strict endpoint normalizer returning `Err` on invalid or non-HTTPS remote URLs.
    pub fn try_normalize_local_endpoint(endpoint: &str, mode: &str) -> Result<String> {
        LocalEngineConfig::parse_and_validate_endpoint(endpoint, mode, false)
    }

    /// Normalizes local engine endpoints using parsed URL components so standard Ollama (`:11434`)
    /// and Magnitude (`:10100`) base URLs (HTTP or HTTPS, any loopback host including `127.0.0.2`,
    /// `[::1]`, and `localhost`) resolve consistently to `/v1` and `/inference/v1` (`M-06`).
    /// H-07: Fails CLOSED (returns empty string) on invalid or plaintext non-loopback endpoints
    /// rather than silently restoring the raw unvalidated URL!
    pub fn normalize_local_endpoint(endpoint: &str, mode: &str) -> String {
        Self::try_normalize_local_endpoint(endpoint, mode).unwrap_or_default()
    }

    /// M16-02 + M17-01: Synchronized monotonic generation counter guarding RAM & disk quota/dashboard
    /// cache publication against concurrent invalidation races.
    pub fn quota_cache_epoch() -> u64 {
        quota_cache_lock()
            .lock()
            .map(|g| *g)
            .unwrap_or_else(|e| *e.into_inner())
    }

    /// M17-01: Conditionally publishes RAM and/or disk cache updates ONLY while holding the
    /// invalidation mutex and confirming `current_epoch == expected_epoch` (zero TOCTOU race!).
    pub fn publish_if_quota_epoch<F: FnOnce()>(expected_epoch: u64, publish: F) -> bool {
        let guard = match quota_cache_lock().lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if *guard != expected_epoch {
            return false;
        }
        publish();
        true
    }

    /// M15-02 + M16-02 + M17-01: Serialized central cache invalidation across epoch, warm RAM caches,
    /// economics cache, and `weekly_cache.json`.
    pub fn invalidate_quota_caches() {
        let mut guard = match quota_cache_lock().lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        *guard = guard.saturating_add(1);
        crate::warm_cache::evict_prefix("adaptive");
        crate::warm_cache::evict_prefix("weekly_coordinator");
        crate::warm_cache::evict_prefix("economics:");
        crate::warm_cache::evict_prefix("topology");
        crate::warm_cache::evict_prefix("agora");
        crate::economics::invalidate_economics_cache();
        if !cfg!(test) {
            let _ = std::fs::remove_file(Self::home_dir().join("weekly_cache.json"));
        }
    }

    pub fn base_url(&self) -> String {
        format!("http://{}:{}", self.server.host, self.server.port)
    }

    /// P2 + H-05: Exact-catalog -> parameter-size -> tagless-family footprint estimator (in MiB).
    /// Ensures BOTH exact catalog models without `<num>b` (e.g. `qwen4:latest` = ~36.8 GB) AND
    /// explicitly tagged larger variants (e.g. `deepseek-r1:70b` = ~44.4 GB, NEVER inheriting `14b`!)
    /// receive safe, conservative footprints!
    pub fn estimate_external_model_footprint_mb(model_name: &str) -> Option<u64> {
        Self::estimate_external_model_footprint_mb_inner(model_name, true)
    }

    fn estimate_external_model_footprint_mb_inner(model_name: &str, allow_alias: bool) -> Option<u64> {
        let lower = model_name.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }
        let catalog = crate::catalog::all_models();
        let is_unqualified = !lower.contains(':') || lower.ends_with(":latest");
        let base_no_tag = lower.split(':').next().unwrap_or(&lower);

        // 1. EXACT catalog match first (exact id, exact source_ref, or `<tagless-source-ref>:latest`)
        let mut exact_gb: Option<f64> = None;
        for spec in &catalog {
            let id_l = spec.id.to_ascii_lowercase();
            let ref_l = spec.source_ref.to_ascii_lowercase();
            let exact_latest = !ref_l.contains(':') && lower == format!("{ref_l}:latest");
            if lower == id_l || lower == ref_l || exact_latest {
                let total_gb = (spec.size_gb as f64) + (spec.kv_cache_gb as f64).min(2.5);
                exact_gb = Some(exact_gb.map_or(total_gb, |cur| cur.max(total_gb)));
            }
        }
        if let Some(gb) = exact_gb {
            return Some((gb * 1024.0).round() as u64);
        }

        // 2. Explicit parameter-size `<num>b` token BEFORE tagless family matching so `deepseek-r1:70b`
        // NEVER inherits a smaller `deepseek-r1:14b` catalog entry (`H-05`)!
        let bytes = lower.as_bytes();
        let mut best_b: Option<f64> = None;
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i].is_ascii_digit() {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == b'b' {
                    let prev_ok = start == 0
                        || matches!(bytes[start - 1], b'-' | b'_' | b':' | b'/' | b' ' | b'.');
                    let next_ok = i + 1 >= bytes.len()
                        || !bytes[i + 1].is_ascii_alphanumeric();
                    let is_active_tag = start > 0 && bytes[start - 1] == b'a';
                    if prev_ok && next_ok && !is_active_tag {
                        if let Ok(val) = lower[start..i].parse::<f64>() {
                            if (0.5..=1000.0).contains(&val) {
                                best_b = Some(best_b.map_or(val, |cur| cur.max(val)));
                            }
                        }
                    }
                }
            } else {
                i += 1;
            }
        }
        if let Some(params_b) = best_b {
            let gb = (params_b * 0.62) + 1.0;
            return Some((gb * 1024.0).round() as u64);
        }

        // 3. Tagless family catalog fallback ONLY for genuinely unqualified references (no explicit tag or `:latest`)
        if is_unqualified {
            let mut family_gb: Option<f64> = None;
            for spec in &catalog {
                let id_l = spec.id.to_ascii_lowercase();
                let ref_l = spec.source_ref.to_ascii_lowercase();
                let ref_base = ref_l.split(':').next().unwrap_or(&ref_l);
                if base_no_tag == id_l || base_no_tag == ref_base {
                    let total_gb = (spec.size_gb as f64) + (spec.kv_cache_gb as f64).min(2.5);
                    family_gb = Some(family_gb.map_or(total_gb, |cur| cur.max(total_gb)));
                }
            }
            if let Some(gb) = family_gb {
                return Some((gb * 1024.0).round() as u64);
            }
        }
        if lower.contains("tiny") || lower.contains("mini") || lower.contains("nano") {
            return Some(5120);
        }
        if lower.contains("rnj-1") {
            return Some(5800);
        }
        // R2-MAG: Resolve opaque Magnitude model IDs (e.g. `local:source-q4_k_m:...`) via
        // cached human-friendly `/inference/v1/models` labels (e.g. `qwen3.5:9b`) so placement
        // classification reflects the real model instead of falling back to `Unknown` / `Mixed`.
        if allow_alias {
            if let Some(label) = resolve_magnitude_model_label(model_name) {
                if !label.eq_ignore_ascii_case(model_name.trim()) {
                    return Self::estimate_external_model_footprint_mb_inner(&label, false);
                }
            }
        }
        None
    }

    /// M9: Bounded GGUF v2/v3 metadata header reader extracting `*.block_count` (transformer layer count)
    /// without loading tensors or allocating large strings. Returns `None` cleanly for non-GGUF or unreadable files.
    pub(crate) fn read_gguf_block_count(path: &Path) -> Option<u32> {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = std::fs::File::open(path).ok()?;
        let mut hdr = [0u8; 24];
        f.read_exact(&mut hdr).ok()?;
        if &hdr[0..4] != b"GGUF" {
            return None;
        }
        let version = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        if !(2..=3).contains(&version) {
            return None;
        }
        let kv_count = u64::from_le_bytes(hdr[16..24].try_into().ok()?);
        let max_kvs = kv_count.min(256);

        fn read_u32_le(f: &mut std::fs::File) -> Option<u32> {
            let mut b = [0u8; 4];
            f.read_exact(&mut b).ok()?;
            Some(u32::from_le_bytes(b))
        }
        fn read_u64_le(f: &mut std::fs::File) -> Option<u64> {
            let mut b = [0u8; 8];
            f.read_exact(&mut b).ok()?;
            Some(u64::from_le_bytes(b))
        }
        fn scalar_size(vtype: u32) -> Option<u64> {
            match vtype {
                0 | 1 | 7 => Some(1),
                2 | 3 => Some(2),
                4 | 5 | 6 => Some(4),
                10 | 11 | 12 => Some(8),
                _ => None,
            }
        }

        for _ in 0..max_kvs {
            let klen = read_u64_le(&mut f)?;
            if klen == 0 || klen > 512 {
                return None;
            }
            let mut kbuf = vec![0u8; klen as usize];
            f.read_exact(&mut kbuf).ok()?;
            let key = std::str::from_utf8(&kbuf).ok()?;
            let vtype = read_u32_le(&mut f)?;

            if key.ends_with(".block_count") {
                let blocks = match vtype {
                    4 => read_u32_le(&mut f)?,
                    5 => u32::try_from(read_u32_le(&mut f)? as i32).ok()?,
                    10 => u32::try_from(read_u64_le(&mut f)?).ok()?,
                    11 => u32::try_from(read_u64_le(&mut f)? as i64).ok()?,
                    _ => return None,
                };
                if (1..=Self::GGUF_MAX_SUPPORTED_BLOCKS).contains(&blocks) {
                    return Some(blocks);
                }
                return None;
            }

            if let Some(sz) = scalar_size(vtype) {
                f.seek(SeekFrom::Current(sz as i64)).ok()?;
            } else if vtype == 8 {
                let slen = read_u64_le(&mut f)?;
                if slen > 16 * 1024 * 1024 {
                    return None;
                }
                f.seek(SeekFrom::Current(slen as i64)).ok()?;
            } else if vtype == 9 {
                let elem_type = read_u32_le(&mut f)?;
                let elem_count = read_u64_le(&mut f)?;
                if let Some(esz) = scalar_size(elem_type) {
                    let total = elem_count.checked_mul(esz)?;
                    if total > 256 * 1024 * 1024 {
                        return None;
                    }
                    f.seek(SeekFrom::Current(total as i64)).ok()?;
                } else if elem_type == 8 && elem_count <= 2048 {
                    for _ in 0..elem_count {
                        let slen = read_u64_le(&mut f)?;
                        if slen > 1024 * 1024 {
                            return None;
                        }
                        f.seek(SeekFrom::Current(slen as i64)).ok()?;
                    }
                } else {
                    return None;
                }
            } else {
                return None;
            }
        }
        None
    }

    /// C10-L03: Single shared upper bound for parsed GGUF `block_count` metadata so unknown-metadata
    /// offload estimation ALWAYS uses the exact same `GGUF_MAX_SUPPORTED_BLOCKS + 1` denominator (513)
    /// as the largest known architecture!
    const GGUF_MAX_SUPPORTED_BLOCKS: u32 = 512;

    /// M9 + F-M08 + H-05 + C10-L03: Computes maximum model weight MiB that can reside in GPU VRAM for
    /// `managed_llama_server`:
    /// - `gpu_layers == 0`: CPU-only -> `0` VRAM (100% host RAM)
    /// - `gpu_layers < 0`: `-fit on` auto-fit -> `usable_vram_mb`
    /// - `gpu_layers > 0` WITH verified GGUF `block_count`: scaled strictly by `gpu_layers / (block_count + 1)`
    /// - `gpu_layers > 0` WITH UNKNOWN layer metadata: NEVER infers complete offload (`0` spill)!
    ///   Uses `GGUF_MAX_SUPPORTED_BLOCKS + 1` (513) denominator capped at 50% offload credit so
    ///   unreadable metadata is ALWAYS at least as conservative as ANY verified GGUF architecture!
    fn managed_max_vram_weights_mb(
        gpu_layers: i32,
        usable_vram_mb: u64,
        weights_mb: u64,
        model_path: Option<&str>,
    ) -> u64 {
        if gpu_layers == 0 || usable_vram_mb == 0 {
            return 0;
        }
        if gpu_layers < 0 {
            return usable_vram_mb;
        }
        let req_layers = gpu_layers as u32;
        if let Some(blocks) = model_path.and_then(|p| Self::read_gguf_block_count(Path::new(p))) {
            let effective_total_layers = blocks.saturating_add(1).max(1);
            if req_layers >= effective_total_layers {
                return usable_vram_mb;
            }
            let frac = (req_layers as f64) / (effective_total_layers as f64);
            let layer_offload_mb = ((weights_mb as f64) * frac).floor() as u64;
            return layer_offload_mb.min(usable_vram_mb);
        }
        // F-M08 + N-M01 + C10-L03: Unknown GGUF layer count — derive denominator from the exact
        // `GGUF_MAX_SUPPORTED_BLOCKS + 1` (513) bound capped at 50% offload credit so unknown metadata
        // NEVER admits an earlier RAM threshold than even a 512-block verified architecture!
        let conservative_unknown_denom = (Self::GGUF_MAX_SUPPORTED_BLOCKS as f64) + 1.0;
        let frac = ((req_layers as f64) / conservative_unknown_denom).min(0.50);
        let layer_offload_mb = ((weights_mb as f64) * frac).floor() as u64;
        layer_offload_mb.min(usable_vram_mb)
    }

    /// P2: Classifies where the active local coding model lives (`VramOnly | VramRam | VramRamNvme | Unknown`),
    /// honoring BOTH managed GGUF files AND external Magnitude/Ollama/LM Studio models (for_coder_role)!
    pub fn estimated_model_placement(&self, vram_total_mb: Option<u64>) -> ModelPlacement {
        let le = self.local_engine.for_coder_role();
        let usable_vram_mb = vram_total_mb.unwrap_or(0).saturating_sub(1536);
        let is_magnitude = LocalEngineConfig::is_magnitude_endpoint(&le.endpoint);

        if le.mode == "managed_llama_server" {
            let mut weights_bytes = 0u64;
            if let Some(p) = le.model_path.as_deref() {
                if let Ok(meta) = std::fs::metadata(p) {
                    weights_bytes = weights_bytes.saturating_add(meta.len());
                }
            }
            if let Some(p) = le.ple_path.as_deref() {
                if let Ok(meta) = std::fs::metadata(p) {
                    weights_bytes = weights_bytes.saturating_add(meta.len());
                }
            }
            if weights_bytes == 0 {
                return ModelPlacement::Unknown;
            }
            let weights_mb = weights_bytes / (1024 * 1024);
            let max_vram_weights_mb = Self::managed_max_vram_weights_mb(
                le.gpu_layers,
                usable_vram_mb,
                weights_mb,
                le.model_path.as_deref(),
            );
            if max_vram_weights_mb > 0 && weights_mb <= max_vram_weights_mb {
                return ModelPlacement::VramOnly;
            }
            return ModelPlacement::VramRam;
        }

        let Some(est_mb) = Self::estimate_external_model_footprint_mb(&le.model) else {
            // M-03: Never guess `VramOnly` for unrecognized models (Magnitude OR non-Magnitude)!
            return ModelPlacement::Unknown;
        };

        if is_magnitude {
            // M-03: Never assume verified `VramOnly` for Magnitude MoE tiers from parameter-count
            // heuristics alone — Magnitude manages dynamic VRAM/RAM/NVMe tiering and runtime buffers,
            // so keep conservative tiered classification (`VramRam` / `VramRamNvme`) until actual
            // zero-spill telemetry is confirmed.
            let overflow_mb = est_mb.saturating_sub(usable_vram_mb);
            let ram_budget_mb = peek_magnitude_hardware_cached()
                .and_then(|h| h.ram_budget_mb.or_else(|| h.ram_total_mb.map(|r| r / 2)))
                .unwrap_or(16_384);
            if overflow_mb > ram_budget_mb {
                return ModelPlacement::VramRamNvme;
            }
            return ModelPlacement::VramRam;
        }

        if usable_vram_mb > 0 && est_mb <= usable_vram_mb {
            return ModelPlacement::VramOnly;
        }
        ModelPlacement::VramRam
    }

    /// P2: Estimates how many MiB of system RAM the active coder local model will spill outside GPU VRAM.
    /// NEVER returns `0` blindly for external Magnitude or large MoE/dense models that exceed VRAM —
    /// preventing the RAM admission guard from dropping to the `0.7 GB` pure-VRAM floor on MoE (`M-03`)!
    pub fn estimated_ram_spill_mb(&self, vram_total_mb: Option<u64>) -> u64 {
        let le = self.local_engine.for_coder_role();
        // Reserve ~1.5 GiB of VRAM for KV cache + Windows desktop compositor
        let usable_vram_mb = vram_total_mb.unwrap_or(0).saturating_sub(1536);

        if le.mode == "managed_llama_server" {
            let mut weights_bytes = 0u64;
            if let Some(p) = le.model_path.as_deref() {
                if let Ok(meta) = std::fs::metadata(p) {
                    weights_bytes = weights_bytes.saturating_add(meta.len());
                }
            }
            if let Some(p) = le.ple_path.as_deref() {
                if let Ok(meta) = std::fs::metadata(p) {
                    weights_bytes = weights_bytes.saturating_add(meta.len());
                }
            }
            if weights_bytes == 0 {
                // H-05 + M9: Never return 0 spill for unmeasured/unknown managed weights (`ModelPlacement::Unknown`)!
                let est = Self::estimate_external_model_footprint_mb(&le.model).unwrap_or(6144);
                let max_vram = Self::managed_max_vram_weights_mb(
                    le.gpu_layers,
                    usable_vram_mb,
                    est,
                    le.model_path.as_deref(),
                );
                return est.saturating_sub(max_vram).max(2048);
            }
            let weights_mb = weights_bytes / (1024 * 1024);
            let max_vram_weights_mb = Self::managed_max_vram_weights_mb(
                le.gpu_layers,
                usable_vram_mb,
                weights_mb,
                le.model_path.as_deref(),
            );
            return weights_mb.saturating_sub(max_vram_weights_mb);
        }

        let is_magnitude = LocalEngineConfig::is_magnitude_endpoint(&le.endpoint);
        match Self::estimate_external_model_footprint_mb(&le.model) {
            Some(est_mb) => {
                let overflow = est_mb.saturating_sub(usable_vram_mb);
                if is_magnitude {
                    // M-03: Cap RAM spill at the Magnitude RAM budget when spilling further to NVMe,
                    // AND preserve at least a 2 GiB conservative host-RAM floor for Magnitude MoEs
                    // even on 24 GB GPUs so the 0.7 GB pure-VRAM floor exemption never activates blindly!
                    let ram_cap = peek_magnitude_hardware_cached()
                        .and_then(|h| h.ram_budget_mb.or_else(|| h.ram_total_mb.map(|r| r / 2)))
                        .unwrap_or(16_384);
                    overflow.max(2048).min(ram_cap)
                } else {
                    overflow
                }
            }
            None if is_magnitude => {
                // Conservative fail-safe floor (6 GiB spill) for unrecognized Magnitude models so
                // RAM guard NEVER treats an unknown MoE as pure-VRAM!
                6144
            }
            None => {
                // H-05: Conservative fail-safe spill estimate for unrecognized non-catalog models without
                // a parameter suffix — assumes a 20 GiB mid-large footprint so unknown large weights NEVER
                // receive zero estimated spill on <= 16 GiB GPUs!
                20_480u64.saturating_sub(usable_vram_mb)
            }
        }
    }

    /// Effective minimum free system RAM (MiB) required to safely cold-start the configured local model.
    pub fn effective_min_free_ram_mb(&self, vram_total_mb: Option<u64>) -> u64 {
        let base = self.routing.min_free_ram_mb.max(1024);
        let spill = self.estimated_ram_spill_mb(vram_total_mb);
        if spill > 0 {
            // Hybrid GPU+RAM / Magnitude MoE model needs the spill size + 2 GiB OS breathing room
            base.max(spill.saturating_add(2048))
        } else {
            base
        }
    }
}

const MAX_CLI_JSON_BYTES: u64 = 256 * 1024; // 256 KiB hard cap on read-only CLI JSON output (`M-01`)

static MAGNITUDE_HW_CACHE: std::sync::OnceLock<
    std::sync::Mutex<Option<(std::time::Instant, MagnitudeHardwareSnapshot)>>,
> = std::sync::OnceLock::new();

static MAGNITUDE_MODEL_LABEL_CACHE: std::sync::OnceLock<
    std::sync::RwLock<std::collections::BTreeMap<String, String>>,
> = std::sync::OnceLock::new();

/// R2-MAG: Merges human-friendly Magnitude model labels (`id` -> `name`) from `/inference/v1/models`.
pub fn cache_magnitude_model_labels(labels: &std::collections::BTreeMap<String, String>) {
    if labels.is_empty() {
        return;
    }
    let cache = MAGNITUDE_MODEL_LABEL_CACHE
        .get_or_init(|| std::sync::RwLock::new(std::collections::BTreeMap::new()));
    if let Ok(mut w) = cache.write() {
        for (id, label) in labels {
            let k = id.trim();
            let v = label.trim();
            if !k.is_empty() && !v.is_empty() && (w.len() < 256 || w.contains_key(k)) {
                w.insert(k.to_string(), v.to_string());
            }
        }
    }
}

/// R2-MAG: Looks up the cached human-friendly display label for a Magnitude model ID.
pub fn resolve_magnitude_model_label(model_id: &str) -> Option<String> {
    let key = model_id.trim();
    if key.is_empty() {
        return None;
    }
    let cache = MAGNITUDE_MODEL_LABEL_CACHE.get()?;
    cache.read().ok().and_then(|r| r.get(key).cloned())
}

static MAGNITUDE_MODEL_MIN_EFFORT_CACHE: std::sync::OnceLock<
    std::sync::RwLock<std::collections::BTreeMap<String, Option<String>>>,
> = std::sync::OnceLock::new();

/// Selects the lowest-cost supported `reasoning_effort` for coding tool-calls.
pub fn select_min_coding_reasoning_effort(supported_efforts: &[String]) -> Option<String> {
    if supported_efforts.is_empty() {
        return None;
    }
    const PRIORITY: [&str; 5] = ["none", "minimal", "low", "medium", "high"];
    for target in PRIORITY {
        if let Some(found) = supported_efforts
            .iter()
            .map(|s| s.trim())
            .find(|s| !s.is_empty() && s.eq_ignore_ascii_case(target))
        {
            return Some(found.to_string());
        }
    }
    supported_efforts
        .iter()
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// Caches the lowest supported `reasoning_effort` (or `None` when unsupported) per Magnitude model ID.
pub fn cache_magnitude_model_efforts(
    efforts: &std::collections::BTreeMap<String, Option<String>>,
) {
    if efforts.is_empty() {
        return;
    }
    let cache = MAGNITUDE_MODEL_MIN_EFFORT_CACHE
        .get_or_init(|| std::sync::RwLock::new(std::collections::BTreeMap::new()));
    if let Ok(mut w) = cache.write() {
        for (id, effort) in efforts {
            let k = id.trim();
            if !k.is_empty() && (w.len() < 256 || w.contains_key(k)) {
                w.insert(k.to_string(), effort.clone());
            }
        }
    }
}

/// Resolves the `reasoning_effort` to send to Magnitude for coding agents.
/// Prefers cached `/inference/v1/models` metadata (`None` = omit field); falls back on cold start
/// to `"low"` for Muse Glimmer (whose template rejects `"none"`) and `"none"` otherwise.
pub fn resolve_magnitude_coding_reasoning_effort(model_id: &str) -> Option<String> {
    let key = model_id.trim();
    if !key.is_empty() {
        if let Some(cache) = MAGNITUDE_MODEL_MIN_EFFORT_CACHE.get() {
            if let Ok(r) = cache.read() {
                if let Some(cached) = r.get(key) {
                    return cached.clone();
                }
            }
        }
    }
    let lower = key.to_ascii_lowercase();
    if lower.contains("muse-glimmer") || lower.contains("muse_glimmer") {
        Some("low".to_string())
    } else {
        Some("none".to_string())
    }
}

static MAGNITUDE_HW_ASYNC_FLIGHT: std::sync::OnceLock<tokio::sync::Mutex<()>> =
    std::sync::OnceLock::new();

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MagnitudeRecommendedModel {
    pub base: String,
    pub model_id: String,
    pub display_name: String,
    pub variant_label: String,
    pub meets_target: bool,
    pub is_moe: bool,
    pub params_b: Option<f32>,
    pub active_b: Option<f32>,
    pub intelligence: Option<u8>,
    pub speculative_method: Option<String>,
    pub residency_tag: Option<String>,
    pub storage_gb: Option<f32>,
    pub required_ram_gb: Option<f32>,
    pub estimated_tps: Option<f32>,
    pub context_k: u32,
}

static MAGNITUDE_RECOMMEND_CACHE: std::sync::OnceLock<
    std::sync::Mutex<Option<(std::time::Instant, Vec<MagnitudeRecommendedModel>)>>,
> = std::sync::OnceLock::new();

static MAGNITUDE_RECOMMEND_FLIGHT: std::sync::OnceLock<tokio::sync::Mutex<()>> =
    std::sync::OnceLock::new();

fn normalize_speculative_tag(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if t.eq_ignore_ascii_case("mtp") {
        Some("MTP".to_string())
    } else if t.eq_ignore_ascii_case("dflash2") {
        Some("DFlash2".to_string())
    } else if t.eq_ignore_ascii_case("dflash") {
        Some("DFlash".to_string())
    } else if t.eq_ignore_ascii_case("dspark") {
        Some("DSpark".to_string())
    } else {
        Some(t.to_string())
    }
}

/// R3-MAG: Parses real `magnitude models recommend --json` output into hardware-assessed cards.
/// Keeps only entries where `servingState.assessment._tag == "Fits"` and `modelId` is non-empty.
pub fn parse_magnitude_recommendations_json(
    val: &serde_json::Value,
) -> Vec<MagnitudeRecommendedModel> {
    let Some(arr) = val.get("models").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in arr {
        let Some(model) = entry.get("model") else {
            continue;
        };
        let Some(model_id) = model
            .get("modelId")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let serving = model.get("servingState");
        let assessment = serving.and_then(|s| s.get("assessment"));
        if assessment.and_then(|a| a.get("_tag")).and_then(|v| v.as_str()) != Some("Fits") {
            continue;
        }
        let base = entry
            .get("base")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(model_id)
            .to_string();
        let meets_target = entry
            .get("meetsTarget")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let pres = model.get("presentation");
        let display_name = pres
            .and_then(|p| p.get("displayName"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&base)
            .to_string();
        let variant_label = pres
            .and_then(|p| p.get("variantLabel"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let explore = model.get("explore");
        let param = explore.and_then(|e| e.get("parameterization"));
        let is_moe = param
            .and_then(|p| p.get("architecture"))
            .and_then(|v| v.as_str())
            .map(|a| a.to_ascii_lowercase().contains("moe") || a.to_ascii_lowercase().contains("mixtureofexperts"))
            .unwrap_or(false);
        let params_b = param
            .and_then(|p| p.get("totalParameters"))
            .and_then(|v| v.as_f64())
            .filter(|n| *n > 0.0)
            .map(|n| (n / 1_000_000_000.0) as f32);
        let active_b = param
            .and_then(|p| p.get("activeParameters"))
            .and_then(|v| v.as_f64())
            .filter(|n| *n > 0.0)
            .map(|n| (n / 1_000_000_000.0) as f32);
        let intelligence = explore
            .and_then(|e| e.get("intelligence"))
            .and_then(|v| v.as_u64())
            .map(|n| n.min(100) as u8);
        let spec_raw = serving
            .and_then(|s| s.get("speculativeMethod"))
            .and_then(|m| m.get("_tag"))
            .and_then(|v| v.as_str())
            .or_else(|| {
                explore
                    .and_then(|e| e.get("drafter"))
                    .and_then(|d| d.get("method"))
                    .and_then(|m| m.get("_tag"))
                    .and_then(|v| v.as_str())
            });
        let speculative_method = spec_raw.and_then(normalize_speculative_tag);
        let residency = assessment.and_then(|a| a.get("residency"));
        let residency_tag = residency
            .and_then(|r| r.get("_tag"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        let estimated_tps = residency
            .and_then(|r| r.get("performance"))
            .and_then(|p| p.get("samples"))
            .and_then(|s| s.as_array())
            .and_then(|arr| {
                // Prefer explicit decode/generation sample; otherwise take the lowest positive
                // plausible rate so a high prefill burst (e.g. ~2000 tok/s) is never shown as decode speed.
                let mut decode_tps: Option<f64> = None;
                let mut min_tps: Option<f64> = None;
                for s in arr {
                    let Some(val) = s
                        .get("estimatedTokensPerSecond")
                        .and_then(|v| v.as_f64())
                        .filter(|n| *n > 0.0 && *n <= 400.0 && n.is_finite())
                    else {
                        continue;
                    };
                    let tag = s
                        .get("phase")
                        .or_else(|| s.get("kind"))
                        .or_else(|| s.get("label"))
                        .or_else(|| s.get("_tag"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if tag.contains("decode") || tag.contains("gen") || tag.contains("output") {
                        decode_tps = Some(decode_tps.map_or(val, |prev| prev.min(val)));
                    }
                    min_tps = Some(min_tps.map_or(val, |prev| prev.min(val)));
                }
                decode_tps.or(min_tps)
            })
            .map(|n| n as f32);
        let storage_gb = model
            .get("storageBytes")
            .and_then(|v| v.as_f64())
            .filter(|n| *n > 0.0)
            .map(|n| (n / 1_000_000_000.0) as f32);
        let required_ram_gb = assessment
            .and_then(|a| a.get("memory"))
            .and_then(|m| m.get("requiredSystemMemoryBytes"))
            .and_then(|v| v.as_f64())
            .filter(|n| *n > 0.0)
            .map(|n| (n / 1_000_000_000.0) as f32);
        let context_k = assessment
            .and_then(|a| a.get("served"))
            .and_then(|s| s.get("contextLength"))
            .and_then(|v| v.as_u64())
            .map(|n| ((n + 1023) / 1024) as u32)
            .unwrap_or(64);

        out.push(MagnitudeRecommendedModel {
            base,
            model_id: model_id.to_string(),
            display_name,
            variant_label,
            meets_target,
            is_moe,
            params_b,
            active_b,
            intelligence,
            speculative_method,
            residency_tag,
            storage_gb,
            required_ram_gb,
            estimated_tps,
            context_k,
        });
    }
    out
}

fn check_magnitude_recommend_cache() -> Option<Vec<MagnitudeRecommendedModel>> {
    let cache = MAGNITUDE_RECOMMEND_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(g) = cache.lock() {
        if let Some((ts, ref list)) = *g {
            let ttl = if list.is_empty() { 30 } else { 300 };
            if ts.elapsed() < std::time::Duration::from_secs(ttl) {
                return Some(list.clone());
            }
        }
    }
    None
}

/// R3-MAG: Single-flight off-runtime cached probe of `magnitude models recommend --json`.
/// TTL 300s (30s negative miss); returns empty immediately under `#[cfg(test)]`.
pub async fn probe_magnitude_recommendations_cached_async(
    force_refresh: bool,
) -> Vec<MagnitudeRecommendedModel> {
    if cfg!(test) {
        return Vec::new();
    }
    if !force_refresh {
        if let Some(hit) = check_magnitude_recommend_cache() {
            return hit;
        }
    }
    let flight = MAGNITUDE_RECOMMEND_FLIGHT.get_or_init(|| tokio::sync::Mutex::new(()));
    let _guard = flight.lock().await;
    if !force_refresh {
        if let Some(hit) = check_magnitude_recommend_cache() {
            return hit;
        }
    }
    tokio::task::spawn_blocking(|| {
        let mag_bin = crate::llm::LocalEngineManager::find_magnitude_bin()
            .unwrap_or_else(|| "magnitude".to_string());
        let list = run_readonly_cli_json_bounded(&mag_bin, &["models", "recommend", "--json"], 4000)
            .map(|v| parse_magnitude_recommendations_json(&v))
            .unwrap_or_default();
        let cache = MAGNITUDE_RECOMMEND_CACHE.get_or_init(|| std::sync::Mutex::new(None));
        if let Ok(mut g) = cache.lock() {
            *g = Some((std::time::Instant::now(), list.clone()));
        }
        list
    })
    .await
    .unwrap_or_default()
}

/// M-01: Non-blocking bounded process-tree termination — immediately signals `child.kill()` on the
/// caller thread and offloads Windows `taskkill /F /T /PID` + `child.wait()` reaping to a detached
/// cleanup thread so a stalled `taskkill` or hung descendant can NEVER push the caller past deadline!
fn kill_process_tree_and_reap(mut child: std::process::Child) {
    let pid = child.id();
    let _ = child.kill();
    std::thread::spawn(move || {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            if let Ok(mut tk) = std::process::Command::new("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(0x08000000)
                .spawn()
            {
                let tk_deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
                loop {
                    match tk.try_wait() {
                        Ok(Some(_)) | Err(_) => break,
                        Ok(None) if std::time::Instant::now() >= tk_deadline => {
                            let _ = tk.kill();
                            let kill_wait = std::time::Instant::now() + std::time::Duration::from_millis(250);
                            while std::time::Instant::now() < kill_wait {
                                if matches!(tk.try_wait(), Ok(Some(_)) | Err(_)) {
                                    break;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(15));
                            }
                            break;
                        }
                        Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
                    }
                }
            }
        }
        #[cfg(not(windows))]
        let _ = pid;
        let _ = child.kill();
        let wait_deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        loop {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) if std::time::Instant::now() >= wait_deadline => break,
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
            }
        }
    });
}

fn run_readonly_cli_json_bounded(
    bin: &str,
    args: &[&str],
    timeout_ms: u64,
) -> Option<serde_json::Value> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;

    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take()?;

    // M-01 + C2-M01: Concurrently drain stdout on a detached reader thread with a strict byte cap
    // and bounded timeout — NEVER block on `reader_handle.join()` when a timeout, overflow, or
    // descendant holding an inherited stdout handle occurs!
    let (tx, rx) = mpsc::sync_channel::<Option<Vec<u8>>>(1);
    let _reader_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut limited = stdout.take(MAX_CLI_JSON_BYTES + 1);
        let res = match limited.read_to_end(&mut buf) {
            Ok(_) if (buf.len() as u64) <= MAX_CLI_JSON_BYTES => Some(buf),
            _ => None, // overflow or I/O error
        };
        let _ = tx.send(res);
    });

    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    let mut reader_result: Option<Option<Vec<u8>>> = None;

    let exit_ok = loop {
        if reader_result.is_none() {
            if let Ok(res) = rx.try_recv() {
                if res.is_none() {
                    // Stdout overflowed 256 KiB cap — terminate process tree off-deadline & return immediately!
                    kill_process_tree_and_reap(child);
                    return None;
                }
                reader_result = Some(res);
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    kill_process_tree_and_reap(child);
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            Err(_) => {
                kill_process_tree_and_reap(child);
                return None;
            }
        }
    };

    if !exit_ok {
        return None;
    }

    let bytes = match reader_result {
        Some(Some(b)) => b,
        Some(None) => return None,
        None => {
            // Bounded wait for EOF even if an orphaned descendant kept stdout open (`C2-M01`)!
            let rem = deadline
                .saturating_duration_since(std::time::Instant::now())
                .min(std::time::Duration::from_millis(250));
            match rx.recv_timeout(rem) {
                Ok(Some(b)) => b,
                _ => {
                    kill_process_tree_and_reap(child);
                    return None;
                }
            }
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    serde_json::from_str::<serde_json::Value>(text.trim()).ok()
}

fn json_u64_mb(v: &serde_json::Value, keys_mb: &[&str], keys_gb: &[&str], keys_bytes: &[&str]) -> Option<u64> {
    for k in keys_mb {
        if let Some(n) = v.get(*k).and_then(|x| x.as_f64()).filter(|n| *n > 0.0) {
            return Some(n.round() as u64);
        }
    }
    for k in keys_gb {
        if let Some(n) = v.get(*k).and_then(|x| x.as_f64()).filter(|n| *n > 0.0) {
            return Some((n * 1024.0).round() as u64);
        }
    }
    for k in keys_bytes {
        if let Some(n) = v.get(*k).and_then(|x| x.as_u64()).filter(|n| *n > 0) {
            return Some(n / (1024 * 1024));
        }
    }
    None
}

/// P2: Pure parser for `magnitude hardware --json` + `magnitude memory show --json` payloads (`L-02`).
/// Rejects empty `{}` or unrelated JSON lacking any recognized hardware/memory field!
pub fn parse_magnitude_cli_json(
    hw_json: Option<&serde_json::Value>,
    mem_json: Option<&serde_json::Value>,
) -> Option<MagnitudeHardwareSnapshot> {
    let hw_raw = hw_json.filter(|v| v.is_object());
    let mem_raw = mem_json.filter(|v| v.is_object());
    if hw_raw.is_none() && mem_raw.is_none() {
        return None;
    }
    // Magnitude 0.3.40 wraps `hardware --json` inside `{ "hardware": { ... } }` while legacy/mock
    // fixtures use top-level fields. Unwrap transparently so BOTH schemas parse identically!
    let hw_obj = hw_raw.and_then(|h| h.get("hardware").filter(|v| v.is_object()).or(Some(h)));
    let gpu_obj = hw_obj.and_then(|h| {
        h.get("gpu")
            .or_else(|| h.get("gpus").and_then(|a| a.as_array()).and_then(|a| a.first()))
            .or_else(|| {
                h.get("accelerators").and_then(|a| a.as_array()).and_then(|arr| {
                    // Prefer discrete/CUDA accelerator over integrated GPU when multiple are present.
                    arr.iter()
                        .find(|x| {
                            x.get("executors")
                                .and_then(|e| e.as_array())
                                .map(|exs| {
                                    exs.iter().any(|ex| {
                                        ex.get("backend")
                                            .and_then(|b| b.as_str())
                                            .map(|s| s.eq_ignore_ascii_case("cuda") || s.eq_ignore_ascii_case("metal"))
                                            .unwrap_or(false)
                                    })
                                })
                                .unwrap_or(false)
                        })
                        .or_else(|| arr.first())
                })
            })
    });
    let mem_obj = mem_raw
        .or_else(|| hw_obj.and_then(|h| h.get("memory")))
        .or(hw_obj);
    let storage_obj = hw_obj
        .and_then(|h| h.get("storage").or_else(|| h.get("nvme")).or_else(|| h.get("disk")));

    // Helper for Magnitude 0.3.40 `memoryDomains[]` and `pools[]` arrays
    let domain_bytes = |arr_opt: Option<&Vec<serde_json::Value>>, kind_want: &str, keys: &[&str]| -> Option<u64> {
        arr_opt?.iter().find_map(|d| {
            let kind = d.get("kind").and_then(|s| s.as_str()).unwrap_or("");
            if !kind.eq_ignore_ascii_case(kind_want) {
                return None;
            }
            for k in keys {
                if let Some(n) = d.get(*k).and_then(|v| v.as_u64()).filter(|n| *n > 0) {
                    return Some(n / (1024 * 1024));
                }
            }
            None
        })
    };
    let hw_domains = hw_obj.and_then(|h| h.get("memoryDomains").and_then(|a| a.as_array()));
    let mem_pools = mem_raw.and_then(|m| m.get("pools").and_then(|a| a.as_array()));

    let gpu_name = gpu_obj
        .and_then(|g| g.get("name").or_else(|| g.get("model")).and_then(|s| s.as_str()))
        .or_else(|| hw_obj.and_then(|h| h.get("gpu_name").and_then(|s| s.as_str())))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let vram_total_mb = gpu_obj
        .and_then(|g| json_u64_mb(g, &["vram_mb", "memory_mb", "total_mb"], &["vram_gb", "memory_gb"], &["vram_bytes", "memory_bytes", "total_bytes"]))
        .or_else(|| domain_bytes(hw_domains, "PhysicalDevice", &["totalBytes", "effectiveBytes", "physicalBytes"]))
        .or_else(|| domain_bytes(mem_pools, "PhysicalDevice", &["effectiveBytes", "physicalBytes", "totalBytes"]))
        .or_else(|| hw_obj.and_then(|h| json_u64_mb(h, &["vram_mb", "vram_total_mb"], &["vram_gb", "vram_total_gb"], &["vram_bytes"])))
        .or_else(|| mem_obj.and_then(|m| json_u64_mb(m, &["vram_mb", "vram_limit_mb"], &["vram_gb", "vram_limit_gb"], &["vram_bytes", "vram_limit_bytes"])));

    let ram_total_mb = mem_obj
        .and_then(|m| json_u64_mb(m, &["ram_total_mb", "total_ram_mb", "ram_mb"], &["ram_total_gb", "total_ram_gb", "ram_gb"], &["ram_total_bytes", "ram_bytes"]))
        .or_else(|| domain_bytes(mem_pools, "System", &["physicalBytes", "totalBytes", "effectiveBytes"]))
        .or_else(|| domain_bytes(hw_domains, "System", &["totalBytes", "physicalBytes"]))
        .or_else(|| hw_obj.and_then(|h| json_u64_mb(h, &["ram_total_mb", "ram_mb"], &["ram_total_gb", "ram_gb"], &["ram_bytes", "totalSystemMemoryBytes"])));

    let ram_budget_mb = mem_obj
        .and_then(|m| {
            json_u64_mb(
                m,
                &["ram_budget_mb", "ram_limit_mb", "max_ram_mb", "cpu_ram_mb"],
                &["ram_budget_gb", "ram_limit_gb", "max_ram_gb", "cpu_ram_gb"],
                &["ram_budget_bytes", "ram_limit_bytes", "max_ram_bytes"],
            )
        })
        .or_else(|| domain_bytes(mem_pools, "System", &["maxBytes", "effectiveBytes"]))
        .or_else(|| domain_bytes(hw_domains, "System", &["availableBytes"]));

    let nvme_read_mb_s = storage_obj
        .and_then(|s| s.get("read_mb_s").or_else(|| s.get("seq_read_mb_s")).or_else(|| s.get("bandwidth_mb_s")).and_then(|v| v.as_f64()))
        .or_else(|| hw_obj.and_then(|h| h.get("nvme_read_mb_s").or_else(|| h.get("disk_read_mb_s")).and_then(|v| v.as_f64())))
        .filter(|v| *v > 0.0)
        .map(|v| v.round() as u64);

    // L-02: Require at least one recognized hardware or memory signal before reporting detection!
    if gpu_name.is_none()
        && vram_total_mb.is_none()
        && ram_total_mb.is_none()
        && ram_budget_mb.is_none()
        && nvme_read_mb_s.is_none()
    {
        return None;
    }

    let mut parts = Vec::new();
    if let Some(v) = vram_total_mb {
        parts.push(format!("{:.0} GB VRAM", v as f64 / 1024.0));
    }
    if let Some(rb) = ram_budget_mb.or(ram_total_mb) {
        parts.push(format!("{:.0} GB RAM", rb as f64 / 1024.0));
    }
    if let Some(nv) = nvme_read_mb_s {
        parts.push(format!("NVMe {nv} MB/s"));
    }
    let tier_summary = if !parts.is_empty() {
        parts.join(" → ")
    } else if let Some(ref g) = gpu_name {
        format!("{g} (partial CLI telemetry)")
    } else {
        "Partial hardware profile".to_string()
    };

    Some(MagnitudeHardwareSnapshot {
        detected: true,
        source: "magnitude_cli".to_string(),
        gpu_name,
        vram_total_mb,
        ram_total_mb,
        ram_budget_mb,
        nvme_read_mb_s,
        tier_summary,
        probed_at: chrono::Utc::now().to_rfc3339(),
    })
}

/// Non-blocking cache read for sync helpers (`estimated_model_placement` / `estimated_ram_spill_mb`)
/// so Tokio runtime threads are NEVER blocked by subprocess probes (`M-01`).
pub fn peek_magnitude_hardware_cached() -> Option<MagnitudeHardwareSnapshot> {
    if cfg!(test) {
        return None;
    }
    let cache = MAGNITUDE_HW_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(g) = cache.lock() {
        if let Some((ts, ref snap)) = *g {
            if ts.elapsed() < std::time::Duration::from_secs(180) {
                return if snap.detected { Some(snap.clone()) } else { None };
            }
        }
    }
    None
}

fn probe_magnitude_hardware_blocking_uncached() -> Option<MagnitudeHardwareSnapshot> {
    // L-02: Probe both read-only commands independently so `memory show` still populates when `hardware` fails!
    let mag_bin = crate::llm::LocalEngineManager::find_magnitude_bin()
        .unwrap_or_else(|| "magnitude".to_string());
    let hw_json = run_readonly_cli_json_bounded(&mag_bin, &["hardware", "--json"], 3500);
    let mem_json = run_readonly_cli_json_bounded(&mag_bin, &["memory", "show", "--json"], 2500);
    let parsed = parse_magnitude_cli_json(hw_json.as_ref(), mem_json.as_ref());
    let to_store = parsed.clone().unwrap_or_else(|| MagnitudeHardwareSnapshot {
        detected: false,
        source: "unavailable".to_string(),
        probed_at: chrono::Utc::now().to_rfc3339(),
        ..Default::default()
    });
    let cache = MAGNITUDE_HW_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(mut g) = cache.lock() {
        *g = Some((std::time::Instant::now(), to_store));
    }
    parsed
}

/// P2 + M-01: Async single-flight, off-runtime (`spawn_blocking`) read-only probe of
/// `magnitude hardware --json` and `magnitude memory show --json` (TTL 180s, <= 2s timeout, 256 KiB cap).
/// Concurrent cache misses coalesce behind `MAGNITUDE_HW_ASYNC_FLIGHT` and NEVER block Tokio workers!
pub async fn probe_magnitude_hardware_cached_async() -> Option<MagnitudeHardwareSnapshot> {
    if cfg!(test) {
        return None;
    }
    if let Some(hit) = check_magnitude_hw_cache_state() {
        return hit;
    }
    let flight = MAGNITUDE_HW_ASYNC_FLIGHT.get_or_init(|| tokio::sync::Mutex::new(()));
    let _guard = flight.lock().await;
    // Double-check cache after acquiring single-flight lock so coalesced waiters reuse the fresh result!
    if let Some(hit) = check_magnitude_hw_cache_state() {
        return hit;
    }
    tokio::task::spawn_blocking(probe_magnitude_hardware_blocking_uncached)
        .await
        .ok()
        .flatten()
}

/// Returns `Some(cached_opt)` when cache is warm (positive hit cached 180s; negative miss cached
/// only 15s so transient boot-time misses recover immediately!).
fn check_magnitude_hw_cache_state() -> Option<Option<MagnitudeHardwareSnapshot>> {
    let cache = MAGNITUDE_HW_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(g) = cache.lock() {
        if let Some((ts, ref snap)) = *g {
            let ttl = if snap.detected { 180 } else { 15 };
            if ts.elapsed() < std::time::Duration::from_secs(ttl) {
                return Some(if snap.detected { Some(snap.clone()) } else { None });
            }
        }
    }
    None
}

/// Sync cached lookup for non-async callers (returns warm cache immediately without blocking Tokio).
#[allow(dead_code)]
pub fn probe_magnitude_hardware_cached() -> Option<MagnitudeHardwareSnapshot> {
    if cfg!(test) {
        return None;
    }
    if let Some(hit) = check_magnitude_hw_cache_state() {
        return hit;
    }
    // Never spawn blocking subprocesses on a Tokio worker thread; async callers must use `probe_magnitude_hardware_cached_async`.
    if tokio::runtime::Handle::try_current().is_ok() {
        return None;
    }
    probe_magnitude_hardware_blocking_uncached()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuInfo {
    pub name: String,
    pub vram_total_mb: u64,
    pub vram_used_mb: u64,
    pub vram_free_mb: u64,
    pub utilization_pct: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareProfile {
    pub os: String,
    pub arch: String,
    pub cpu_brand: String,
    pub cpu_cores: usize,
    pub ram_total_mb: u64,
    pub ram_available_mb: u64,
    pub equinox_rss_mb: f64,
    pub gpu: Option<GpuInfo>,
    pub recommended_quant: String,
    pub recommended_note: String,
}

fn static_cpu_info() -> &'static (String, usize) {
    static CPU: OnceLock<(String, usize)> = OnceLock::new();
    CPU.get_or_init(|| {
        let mut sys = System::new();
        sys.refresh_cpu_all();
        let brand = sys
            .cpus()
            .first()
            .map(|c| c.brand().trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Unknown CPU".to_string());
        let cores = sys.cpus().len().max(1);
        (brand, cores)
    })
}

fn hw_cache() -> &'static Mutex<Option<(Instant, HardwareProfile)>> {
    static HW: OnceLock<Mutex<Option<(Instant, HardwareProfile)>>> = OnceLock::new();
    HW.get_or_init(|| Mutex::new(None))
}

/// H-05: Fresh, uncached available host RAM reading (in MiB, <0.5ms) for cold-load admission checks
/// so sudden memory pressure from parallel IDEs/tests is NEVER masked by the 15s `detect_hardware()` cache!
pub fn fresh_ram_available_mb() -> u64 {
    let mut sys = System::new();
    sys.refresh_memory();
    sys.available_memory() / (1024 * 1024)
}

/// Fast, ultra-lean hardware probe cached for 15s in RAM (drops `~850ms -> <0.02ms` and avoids
/// redundant `System::new_all()` process scans + repeated `nvidia-smi.exe` spawns).
pub fn detect_hardware() -> HardwareProfile {
    if let Ok(g) = hw_cache().lock() {
        if let Some((ts, ref prof)) = *g {
            if ts.elapsed() < Duration::from_secs(15) {
                return prof.clone();
            }
        }
    }
    let fresh = detect_hardware_uncached();
    if let Ok(mut g) = hw_cache().lock() {
        *g = Some((Instant::now(), fresh.clone()));
    }
    fresh
}

fn detect_hardware_uncached() -> HardwareProfile {
    let mut sys = System::new();
    sys.refresh_memory();

    let pid = Pid::from_u32(std::process::id());
    sys.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
    let rss_bytes = sys.process(pid).map(|p| p.memory()).unwrap_or(0);
    let equinox_rss_mb = (rss_bytes as f64) / (1024.0 * 1024.0);

    let (cpu_brand, cpu_cores) = static_cpu_info().clone();

    let ram_total_mb = sys.total_memory() / (1024 * 1024);
    let ram_available_mb = sys.available_memory() / (1024 * 1024);
    let gpu = detect_nvidia_gpu();

    let (recommended_quant, recommended_note) = match (&gpu, ram_total_mb) {
        (Some(g), ram) if g.vram_total_mb >= 24_000 && ram >= 48_000 => (
            "Q5_K_M + PLE Q8_0 (RAM)".to_string(),
            "Full hot-path fits comfortably in VRAM with PLE in RAM (~45-70 tok/s).".to_string(),
        ),
        (Some(g), ram) if g.vram_total_mb >= 15_000 && ram >= 28_000 => (
            "IQ4_XS / Q3_K_M + PLE Q8_0 (--lazy-mode auto)".to_string(),
            "Ideal for 16GB VRAM + 32GB RAM: hot MoE weights on GPU, separate PLE table lazy-mapped in RAM/SSD, KV cache q8_0 + native MTP (~30-50 tok/s).".to_string(),
        ),
        (Some(g), _) if g.vram_total_mb >= 8_000 => (
            "IQ2_XXS / IQ3_XXS + PLE lazy SSD (or 7B-14B dense)".to_string(),
            "8-12GB VRAM: use aggressive MoE quant with PLE streamed via --lazy-mode auto, or a lean 7B-14B coding model.".to_string(),
        ),
        _ => (
            "4B-9B Q4_K_M (CPU/Unified RAM)".to_string(),
            "No discrete NVIDIA GPU detected: prefer compact 4B-9B local models or MLX on Apple Silicon.".to_string(),
        ),
    };

    HardwareProfile {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        cpu_brand,
        cpu_cores,
        ram_total_mb,
        ram_available_mb,
        equinox_rss_mb: (equinox_rss_mb * 10.0).round() / 10.0,
        gpu,
        recommended_quant,
        recommended_note,
    }
}

fn detect_nvidia_gpu() -> Option<GpuInfo> {
    let output = Command::new("nvidia-smi")
        .args([
            "--query-gpu=name,memory.total,memory.used,memory.free,utilization.gpu",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().next()?.trim();
    let parts: Vec<&str> = line.split(',').map(|s| s.trim()).collect();
    if parts.len() < 5 {
        return None;
    }
    Some(GpuInfo {
        name: parts[0].to_string(),
        vram_total_mb: parts[1].parse().ok()?,
        vram_used_mb: parts[2].parse().ok()?,
        vram_free_mb: parts[3].parse().ok()?,
        utilization_pct: parts[4].parse().unwrap_or(0),
    })
}

/// M-04: Verifies `p` is an actual launchable regular file (NEVER a directory!) with executable
/// mode bits on Unix.
fn is_launchable_file(p: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(p) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    true
}

pub fn which_binary(name: &str) -> Option<PathBuf> {
    let candidate = Path::new(name);
    if candidate.is_absolute() && is_launchable_file(candidate) {
        return Some(candidate.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    let exts: Vec<&str> = if cfg!(windows) {
        // Prefer real Windows executables/wrappers BEFORE extensionless npm POSIX shims (`#!/bin/sh`)!
        vec![".exe", ".cmd", ".bat", ".ps1", ""]
    } else {
        vec![""]
    };
    for dir in std::env::split_paths(&path_var) {
        for ext in &exts {
            let file_name = if ext.is_empty() || name.ends_with(ext) {
                name.to_string()
            } else {
                format!("{name}{ext}")
            };
            let full = dir.join(file_name);
            if is_launchable_file(&full) {
                return Some(full);
            }
        }
    }
    None
}

/// Persistent cross-platform CPU load sampler (0..=100%).
/// Avoids the Windows `sysinfo` single-sample 100% spike by keeping a persistent `System`
/// delta baseline (one-time 220ms seed per process, then 0ms accurate refreshes whenever >=250ms elapsed).
pub fn sample_cpu_load_pct(force_fresh: bool) -> u8 {
    static CPU_SAMPLER: OnceLock<Mutex<(System, Instant, u8)>> = OnceLock::new();
    let lock = CPU_SAMPLER.get_or_init(|| {
        let mut sys = System::new();
        sys.refresh_cpu_usage();
        std::thread::sleep(Duration::from_millis(220));
        sys.refresh_cpu_usage();
        let pct = sys.global_cpu_usage().round().clamp(0.0, 100.0) as u8;
        Mutex::new((sys, Instant::now(), pct))
    });
    let Ok(mut guard) = lock.lock() else {
        return 0;
    };
    let min_gap = Duration::from_millis(250);
    if guard.1.elapsed() >= min_gap {
        guard.0.refresh_cpu_usage();
        guard.2 = guard.0.global_cpu_usage().round().clamp(0.0, 100.0) as u8;
        guard.1 = Instant::now();
    } else if force_fresh {
        let rem = min_gap.saturating_sub(guard.1.elapsed());
        if rem > Duration::ZERO {
            std::thread::sleep(rem);
        }
        guard.0.refresh_cpu_usage();
        guard.2 = guard.0.global_cpu_usage().round().clamp(0.0, 100.0) as u8;
        guard.1 = Instant::now();
    }
    guard.2
}

fn quota_cache_lock() -> &'static Mutex<u64> {
    static LOCK: OnceLock<Mutex<u64>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(1))
}

/// C17-CL-L03: Single integer-cent conversion helper shared across config, portfolio, adaptive, and API.
pub fn usd_cents(v: f64) -> i64 {
    (v * 100.0).round() as i64
}

fn is_worktree_container_dir(dir: &Path) -> bool {
    let Some(name) = dir
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
    else {
        return false;
    };
    if matches!(name.as_str(), ".worktrees" | ".equinox-worktrees")
        || name.ends_with("-worktrees")
        || name.ends_with("_worktrees")
    {
        return true;
    }
    if name == "worktrees" {
        if let Some(parent_name) = dir
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
        {
            if matches!(
                parent_name.as_str(),
                ".claude" | ".git" | ".equinox" | ".codex"
            ) {
                return true;
            }
        }
    }
    false
}

/// H34-01: Returns `true` when `path` sits inside a recognized Git worktree container directory
/// (e.g. `.equinox-worktrees`, `.claude/worktrees`, `.worktrees`, `.git/worktrees`).
pub fn is_inside_worktree_container(path: &Path) -> bool {
    let mut cur = path.to_path_buf();
    for _ in 0..32 {
        if !cur.pop() {
            break;
        }
        if is_worktree_container_dir(&cur) {
            return true;
        }
    }
    false
}

/// C2-H02: Deterministic, collision-free repository scope key (`repo:<12-hex-hash>:<basename>`)
/// so distinct repositories with identical basenames (`D:/CompanyA/Equinox` vs `D:/CompanyB/Equinox`)
/// NEVER share memory namespaces!
pub fn canonical_repo_scope(repo_path: &str) -> String {
    use sha2::{Digest, Sha256};
    let p = Path::new(repo_path);
    let root = resolve_git_toplevel_path(p)
        .map(|r| r.to_string_lossy().into_owned())
        .unwrap_or_else(|| repo_path.to_string());
    let norm = normalize_raw_dir_identity(&root);
    if norm.is_empty() {
        return "global".to_string();
    }
    let base = Path::new(&root)
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("repo");
    let mut hasher = Sha256::new();
    hasher.update(norm.as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    format!("repo:{}:{base}", &hex[..12])
}

/// H34-01 + H36-01: Normalizes a raw directory path WITHOUT Git-root folding so durable checkout
/// tracking (`known_checkouts`) and `WatchdogRepoIndex` preserve exact directory identities even
/// after a nested checkout's `.git` marker disappears!
pub fn normalize_raw_dir_identity(raw: &str) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }
    let is_posix_abs = raw.starts_with('/') && !raw.starts_with("//?/");
    let p = if is_posix_abs && cfg!(windows) {
        PathBuf::from(raw)
    } else {
        std::fs::canonicalize(raw).unwrap_or_else(|_| PathBuf::from(raw))
    };
    let s = p.to_string_lossy().into_owned();
    let stripped = s
        .strip_prefix(r"\\?\")
        .or_else(|| s.strip_prefix("//?/"))
        .unwrap_or(&s);
    let mut norm = if cfg!(windows) && !is_posix_abs {
        stripped.replace('\\', "/")
    } else {
        stripped.to_string()
    };
    while norm.len() > 1 && norm.ends_with('/') {
        if norm.len() == 3 && norm.as_bytes()[1] == b':' {
            break;
        }
        norm.pop();
    }
    if path_is_case_insensitive(Path::new(raw)) {
        norm.to_ascii_lowercase()
    } else {
        norm
    }
}

/// M38-04: Explicit tri-state (+ Missing) outcome separating healthy Git roots, confirmed non-Git
/// directories, and malformed/corrupt `.git` metadata or invalidated worktree containers so corrupt
/// Git metadata can NEVER be silently downgraded into an ordinary non-Git directory!
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitCheckoutState {
    ValidGitRoot(PathBuf),
    ConfirmedNonGit,
    MalformedGit,
    Missing,
}

fn format_resolved_checkout_path(
    checkout_root: &Path,
    is_posix_abs: bool,
    case_insensitive: bool,
) -> String {
    let resolved = checkout_root.to_string_lossy().into_owned();
    let is_win_style = resolved.starts_with(r"\\?\")
        || resolved.starts_with("//?/")
        || {
            let b = resolved.as_bytes();
            b.len() >= 3
                && b[0].is_ascii_alphabetic()
                && b[1] == b':'
                && matches!(b[2], b'/' | b'\\')
        }
        || (cfg!(windows) && !is_posix_abs);
    let clean = if is_win_style {
        let stripped = resolved
            .strip_prefix(r"\\?\")
            .or_else(|| resolved.strip_prefix("//?/"))
            .unwrap_or(&resolved);
        let mut norm = stripped.replace('\\', "/");
        while norm.len() > 3 && norm.ends_with('/') {
            norm.pop();
        }
        norm.trim_start_matches("./").to_string()
    } else {
        // Native POSIX path: NEVER convert `\` to `/` and NEVER trim native filename whitespace!
        let mut norm = resolved;
        while norm.len() > 1 && norm.ends_with('/') {
            norm.pop();
        }
        norm.trim_start_matches("./").to_string()
    };
    if case_insensitive {
        clean.to_ascii_lowercase()
    } else {
        clean
    }
}

/// M38-04: Single-observation strict checkout identity snapshot returning
/// `(canonical_checkout_key, is_valid_git_repo)` from ONE `inspect_git_checkout_state` walk!
/// Rejects missing paths, relative paths, non-directories, malformed `.git` metadata, and
/// invalidated worktrees instead of splitting canonical-key computation from Git detection.
pub fn snapshot_checkout_identity_strict(path_raw: &str) -> std::result::Result<(String, bool), String> {
    if path_raw.trim().is_empty() {
        return Err("Caminho de checkout vazio.".into());
    }
    let p = Path::new(path_raw);
    if !p.is_absolute() || !p.is_dir() {
        return Err(format!("Checkout ausente, relativo ou não é diretório (`{path_raw}`)."));
    }
    let is_posix_abs = path_raw.starts_with('/') && !path_raw.starts_with("//?/");
    let canon_p = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    match inspect_git_checkout_state(&canon_p) {
        GitCheckoutState::ValidGitRoot(root) => {
            let root_canon = std::fs::canonicalize(&root).unwrap_or(root);
            let ci = path_is_case_insensitive_with_root(&canon_p, Some(&root_canon));
            let key = format_resolved_checkout_path(&root_canon, is_posix_abs, ci);
            if key.is_empty() {
                Err(format!("Chave canônica vazia para `{path_raw}`."))
            } else {
                Ok((key, true))
            }
        }
        GitCheckoutState::ConfirmedNonGit => {
            // M39-04: Pass `Some(&canon_p)` so case-sensitivity probing NEVER initiates a secondary
            // `resolve_git_toplevel_path` walk — guaranteeing a strict single-observation snapshot!
            let ci = path_is_case_insensitive_with_root(&canon_p, Some(&canon_p));
            let key = format_resolved_checkout_path(&canon_p, is_posix_abs, ci);
            if key.is_empty() {
                Err(format!("Chave canônica vazia para `{path_raw}`."))
            } else {
                Ok((key, false))
            }
        }
        GitCheckoutState::MalformedGit => Err(format!(
            "Metadados `.git` corrompidos, inválidos ou worktree invalidado em `{path_raw}`."
        )),
        GitCheckoutState::Missing => Err(format!("Diretório de checkout ausente (`{path_raw}`).")),
    }
}

/// H36-02 + M36-02 + CL-L36-01 + M38-04: Validates a persisted session checkout against its
/// enqueue-time `expected_canon_key` and `requires_git` expectation using ONE single-snapshot
/// `snapshot_checkout_identity_strict` observation:
/// - Conservatively rejects missing/unverifiable `expected_canon_key` (`None` or empty) or missing
///   `requires_git` (`None` on legacy unmigrated rows)
/// - Rejects missing/non-directory/malformed-Git/invalidated-worktree checkouts
/// - When `requires_git == true`, requires an intact live Git root
/// - Requires live single-snapshot `canonical_key == expected_canon_key` (catching nested collapse!)
pub fn validate_persisted_session_checkout(
    repo_path: &str,
    expected_canon_key: Option<&str>,
    requires_git: Option<bool>,
) -> bool {
    // M37-07: Use `.trim()` exclusively for emptiness checks — preserve verbatim POSIX path bytes!
    let Some(exp_ck) = expected_canon_key.filter(|s| !s.trim().is_empty()) else {
        return false;
    };
    let Some(req_git) = requires_git else {
        return false;
    };
    let Ok((live_ck, live_is_git)) = snapshot_checkout_identity_strict(repo_path) else {
        return false;
    };
    if req_git && !live_is_git {
        return false;
    }
    live_ck == exp_ck
}

fn is_leaf_symlink_or_reparse(path: &Path) -> bool {
    let Ok(meta) = path.symlink_metadata() else {
        return true;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// M40-02 + M41-03: Verifies that `path` itself is NOT a symlink or Windows reparse-point/junction
/// redirecting to another directory (e.g., missing `/P/Child` replaced by symlink `/P/Child -> /P`
/// or a `.git` pointer referencing a junction-backed admin dir), while:
/// - Safely normalizing lexical `.` and `..` components (e.g. `commondir = ../..` or
///   `gitdir: ../../.git/worktrees/live`) without popping through a symlinked directory, AND
/// - Allowing ordinary OS ancestor symlinks such as macOS `/var -> /private/var`.
pub fn path_resolves_without_leaf_redirect(path: &Path) -> bool {
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                // Never pop across a symlink/junction directory (e.g. `symlink_dir/..`)!
                if normalized.file_name().is_some() && is_leaf_symlink_or_reparse(&normalized) {
                    return false;
                }
                if !normalized.pop() {
                    return false;
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    if is_leaf_symlink_or_reparse(&normalized) {
        return false;
    }
    let (Some(parent), Some(name)) = (normalized.parent(), normalized.file_name()) else {
        return false;
    };
    let (Ok(parent_canon), Ok(actual_canon)) = (
        std::fs::canonicalize(parent),
        std::fs::canonicalize(&normalized),
    ) else {
        return false;
    };
    actual_canon == parent_canon.join(name)
}

/// M38-04 + M39-04: Validates real Git `HEAD` syntax matching `git-check-ref-format(1)`:
/// - Rejects multi-line `HEAD` files (only ONE non-empty line permitted)
/// - Symbolic refs (`ref: refs/...`) must have >=2 non-empty `/`-separated components, no `//`,
///   no `..`, no `@{`, no component starting with `.` or ending with `.` or `.lock`, and no
///   forbidden characters (`~ ^ : ? * [ \`, whitespace, ASCII control/DEL)
/// - Detached HEAD must be a 40-char (SHA-1) or 64-char (SHA-256) hexadecimal object ID.
fn is_valid_git_head_content(raw: &str) -> bool {
    let mut non_empty = raw.lines().map(str::trim).filter(|s| !s.is_empty());
    let Some(first) = non_empty.next() else {
        return false;
    };
    if non_empty.next().is_some() {
        return false;
    }
    if let Some(target) = first.strip_prefix("ref:") {
        let r = target.trim();
        if !r.starts_with("refs/")
            || r.ends_with('/')
            || r.ends_with('.')
            || r.contains("//")
            || r.contains("..")
            || r.contains("@{")
        {
            return false;
        }
        if r.bytes().any(|b| {
            b <= 0x20
                || b == 0x7f
                || matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
        }) {
            return false;
        }
        let parts: Vec<&str> = r.split('/').collect();
        if parts.len() < 2 {
            return false;
        }
        return parts.iter().all(|comp| {
            !comp.is_empty()
                && !comp.starts_with('.')
                && !comp.ends_with('.')
                && !comp.ends_with(".lock")
        });
    }
    (first.len() == 40 || first.len() == 64) && first.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CoreWorktreeConfig {
    None,
    Unique(PathBuf),
    Ambiguous,
}

fn is_valid_git_section_name(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
}

fn is_valid_git_var_name(s: &str) -> bool {
    let mut bytes = s.bytes();
    match bytes.next() {
        Some(b) if b.is_ascii_alphabetic() => {
            bytes.all(|b| b.is_ascii_alphanumeric() || b == b'-')
        }
        _ => false,
    }
}

/// M44-02 + M45-01 + M45-02: Validates and parses a Git `[section]` or `[section "subsection"]`
/// header on a SINGLE physical line (matching Git 2.49 byte-for-byte):
/// - Rejects leading spaces before section name (`[ core "x"]` -> Err)
/// - Rejects backslash line continuations inside section names or quoted subsections
/// - Preserves `has_subsection` so `[core "x"]` NEVER overrides `[core]` and `[extensions "x"]`
///   NEVER overrides `[extensions]`!
fn parse_git_section_header(s: &str) -> std::result::Result<(&str, bool, &str), ()> {
    let rest = s.strip_prefix('[').ok_or(())?;
    let mut in_quotes = false;
    let mut escaped = false;
    let mut close_idx = None;
    for (idx, ch) in rest.char_indices() {
        if ch == '\n' || ch == '\r' {
            return Err(());
        }
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            match ch {
                '\\' => escaped = true,
                '"' => in_quotes = false,
                _ => {}
            }
        } else {
            match ch {
                '"' => in_quotes = true,
                ']' => {
                    close_idx = Some(idx);
                    break;
                }
                _ => {}
            }
        }
    }
    let close = close_idx.ok_or(())?;
    let header_inner = &rest[..close];
    let remainder = &rest[close + 1..];
    if let Some(q_start) = header_inner.find('"') {
        let name_part = &header_inner[..q_start];
        // M45-02: Reject leading whitespace inside `[ core "x"]` — only trailing ASCII spaces/tabs
        // between section name and quoted subsection are permitted by Git!
        if name_part.is_empty()
            || name_part.starts_with(' ')
            || name_part.starts_with('\t')
            || !name_part
                .chars()
                .last()
                .map(|c| c == ' ' || c == '\t')
                .unwrap_or(false)
        {
            return Err(());
        }
        let sec_name = name_part.trim_end_matches(|c| c == ' ' || c == '\t');
        if !is_valid_git_section_name(sec_name) {
            return Err(());
        }
        let sub_slice = &header_inner[q_start..];
        if !sub_slice.ends_with('"') || sub_slice.len() < 2 {
            return Err(());
        }
        let mut sub_chars = sub_slice[1..sub_slice.len() - 1].chars();
        while let Some(c) = sub_chars.next() {
            if c == '\\' {
                let Some(next) = sub_chars.next() else {
                    return Err(());
                };
                if next == '\n' || next == '\r' {
                    return Err(());
                }
            } else if c == '"' || c == '\n' || c == '\r' {
                return Err(());
            }
        }
        Ok((sec_name, true, remainder))
    } else {
        if !is_valid_git_section_name(header_inner) {
            return Err(());
        }
        Ok((header_inner, false, remainder))
    }
}

/// M44-01 + M45-02 + M47-02 + L47-03: Single-pass Git 2.49 `config.c::parse_value()` parser
/// starting immediately after `=`:
/// - Unquoted ASCII horizontal whitespace (`' '`, `'\t'`) is ignored while `out` is empty,
///   buffered while `out` is non-empty, discarded before EOL/comment, and FLUSHED before any
///   significant char, quote, or `\` continuation/escape (matching Git 2.49 bit-for-bit so
///   `bare = false \` and `bare = false\t\` preserve the trailing space/tab and fail bool parsing!).
/// - Supports `\` immediately before `\n` or `\r\n` continuations (and unquoted `\` at EOF) ONLY
///   inside values; fails closed on quoted EOF `\`, unterminated quotes, or unknown escapes.
fn parse_git_config_value_stream(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> std::result::Result<String, ()> {
    let mut out = String::new();
    let mut pending_ws = String::new();
    let mut in_quotes = false;
    while let Some(ch) = chars.next() {
        if !in_quotes && (ch == ' ' || ch == '\t') {
            if !out.is_empty() {
                pending_ws.push(ch);
            }
            continue;
        }
        match ch {
            '\\' => {
                // M47-02: Flush pending unquoted whitespace BEFORE continuation/escape (matches Git `config.c`!)
                if !pending_ws.is_empty() {
                    out.push_str(&pending_ws);
                    pending_ws.clear();
                }
                let Some(next) = chars.next() else {
                    // L46-02: Unquoted trailing `\` at EOF ends the value (preserving flushed
                    // pending_ws), while quoted EOF fails closed!
                    if in_quotes {
                        return Err(());
                    }
                    break;
                };
                if next == '\n' {
                    continue;
                }
                if next == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                    continue;
                }
                match next {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'b' => out.push('\x08'),
                    // M43-01: Reject unknown escapes both inside AND outside quotes (matches Git!)
                    _ => return Err(()),
                }
            }
            '"' => {
                if !pending_ws.is_empty() {
                    out.push_str(&pending_ws);
                    pending_ws.clear();
                }
                in_quotes = !in_quotes;
            }
            '#' | ';' if !in_quotes => {
                // Discard trailing unquoted whitespace and skip inline comment to end-of-line
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
                break;
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                    if in_quotes {
                        return Err(());
                    }
                    break;
                }
                if !pending_ws.is_empty() {
                    out.push_str(&pending_ws);
                    pending_ws.clear();
                }
                out.push('\r');
            }
            '\n' => {
                if in_quotes {
                    return Err(());
                }
                break;
            }
            c => {
                if !pending_ws.is_empty() {
                    out.push_str(&pending_ws);
                    pending_ws.clear();
                }
                out.push(c);
            }
        }
    }
    if in_quotes {
        return Err(());
    }
    Ok(out)
}

/// M41-04 + M42-04 + M43-01 + M44-01: Parses a Git-compatible boolean value matching Git 2.49
/// `git_config_bool_or_int` / `git_parse_signed(..., INT_MAX)` byte-for-byte:
/// - `true | yes | on` -> `Ok(true)` (exact, NO whitespace stripping!)
/// - `false | no | off | ""` -> `Ok(false)` (exact, NO whitespace stripping!)
/// - Numeric fallback (`strtol(s, &end, 0)` + `k`/`m`/`g` unit + `|val| <= i32::MAX`):
///   - Strips ONLY leading C `isspace` (` `, `\t`, `\n`, `\r`, `\x0b`, `\x0c`), rejecting trailing whitespace!
///   - Supports `0x`/`0X` hex, leading-`0` OCTAL (`07` -> true, `00` -> false, `08` -> Err!), and base-10
///   - Enforces symmetric signed 32-bit range `[-2147483647, 2147483647]` (`1g` -> true, `2g`/`-2g`/`-2147483648`/`2147483648` -> Err!)
/// - Unrecognized values -> `Err(())` (fail closed!)
fn parse_git_config_bool(val: &str) -> std::result::Result<bool, ()> {
    if val.is_empty()
        || val.eq_ignore_ascii_case("false")
        || val.eq_ignore_ascii_case("no")
        || val.eq_ignore_ascii_case("off")
    {
        return Ok(false);
    }
    if val.eq_ignore_ascii_case("true")
        || val.eq_ignore_ascii_case("yes")
        || val.eq_ignore_ascii_case("on")
    {
        return Ok(true);
    }
    // C `strtol` skips leading ASCII C-locale whitespace (`isspace`), NEVER trailing whitespace!
    let num_s = val.trim_start_matches(|c| {
        matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
    });
    let rest = if let Some(r) = num_s.strip_prefix('-') {
        r
    } else if let Some(r) = num_s.strip_prefix('+') {
        r
    } else {
        num_s
    };
    if rest.is_empty() {
        return Err(());
    }
    let (digits_part, scale_shift): (&str, u32) = match rest.as_bytes().last().copied() {
        Some(b'k' | b'K') if rest.len() > 1 => (&rest[..rest.len() - 1], 10),
        Some(b'm' | b'M') if rest.len() > 1 => (&rest[..rest.len() - 1], 20),
        Some(b'g' | b'G') if rest.len() > 1 => (&rest[..rest.len() - 1], 30),
        _ => (rest, 0),
    };
    if digits_part.is_empty() || digits_part.starts_with('+') || digits_part.starts_with('-') {
        return Err(());
    }
    let parsed_u64 = if let Some(hex) = digits_part
        .strip_prefix("0x")
        .or_else(|| digits_part.strip_prefix("0X"))
    {
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(());
        }
        u64::from_str_radix(hex, 16).map_err(|_| ())?
    } else if digits_part.len() > 1 && digits_part.starts_with('0') {
        // M44-01: C `strtol(..., 0)` parses leading-zero integers as OCTAL (rejects `08`, `09`!)
        if !digits_part.bytes().all(|b| matches!(b, b'0'..=b'7')) {
            return Err(());
        }
        u64::from_str_radix(digits_part, 8).map_err(|_| ())?
    } else {
        if !digits_part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(());
        }
        digits_part.parse::<u64>().map_err(|_| ())?
    };
    // M44-01: Match Git's `git_parse_signed(..., INT_MAX)` symmetric bound `|scaled| <= i32::MAX`!
    let scaled = parsed_u64.checked_shl(scale_shift).ok_or(())?;
    if scale_shift > 0 && (scaled >> scale_shift) != parsed_u64 {
        return Err(());
    }
    if scaled > (i32::MAX as u64) {
        return Err(());
    }
    Ok(scaled != 0)
}

#[derive(Debug, Clone)]
struct ParsedGitConfigFile {
    worktree: CoreWorktreeConfig,
    bare: Option<bool>,
    worktree_config_ext: Option<bool>,
}

/// M38-04 + M39-04 + M40-04 + M41-04 + M42-04 + M43-01 + M43-02 + M44-01 + M44-02:
/// Parses a single Git config file (`config` or `config.worktree`), honoring UTF-8 BOM, backslash
/// logical-line continuations, inline `#`/`;` comments, same-line `[core] bare = true`, strict
/// full-file syntax validation across ALL sections (rejecting malformed assignments like `bare true`
/// and bad escapes in any section!), strict Git 2.49 boolean grammar, and non-NotFound I/O errors!
fn parse_git_config_file(
    cfg_path: &Path,
    worktree_base_dir: &Path,
) -> std::result::Result<ParsedGitConfigFile, ()> {
    match cfg_path.symlink_metadata() {
        Ok(meta) => {
            if !meta.is_file() || !path_resolves_without_leaf_redirect(cfg_path) {
                return Err(());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ParsedGitConfigFile {
                worktree: CoreWorktreeConfig::None,
                bare: None,
                worktree_config_ext: None,
            });
        }
        Err(_) => return Err(()),
    }
    let raw_full = std::fs::read_to_string(cfg_path).map_err(|_| ())?;
    let raw = raw_full.strip_prefix('\u{FEFF}').unwrap_or(&raw_full);
    let mut has_section = false;
    let mut section_kind: u8 = 0; // 0 = other/subsectioned, 1 = bare [core], 2 = bare [extensions]
    let mut bare: Option<bool> = None;
    let mut worktree_config_ext: Option<bool> = None;
    let mut found: Option<(PathBuf, Option<PathBuf>)> = None;
    let mut ambiguous_wt = false;
    let mut chars = raw.chars().peekable();

    // M45-01 + M45-02: Stream state machine matching Git 2.49 `git_parse_source`:
    // - Backslash continuations are recognized ONLY inside values (NEVER in section headers or keys!)
    // - Subsectioned `[core "x"]` / `[extensions "x"]` NEVER affect unsubsectioned `core.*` / `extensions.*`!
    while let Some(&peek) = chars.peek() {
        if matches!(peek, ' ' | '\t' | '\r' | '\n') {
            chars.next();
            continue;
        }
        if peek == '#' || peek == ';' {
            for c in chars.by_ref() {
                if c == '\n' {
                    break;
                }
            }
            continue;
        }
        if peek == '[' {
            // Read section header strictly on ONE physical line (no `\` continuation!)
            let mut hdr_buf = String::new();
            let mut in_q = false;
            let mut esc = false;
            let mut closed = false;
            while let Some(c) = chars.next() {
                if c == '\n' || c == '\r' {
                    return Err(());
                }
                hdr_buf.push(c);
                if esc {
                    esc = false;
                    continue;
                }
                if in_q {
                    if c == '\\' {
                        esc = true;
                    } else if c == '"' {
                        in_q = false;
                    }
                } else if c == '"' {
                    in_q = true;
                } else if c == ']' {
                    closed = true;
                    break;
                }
            }
            if !closed {
                return Err(());
            }
            let (sec_name, has_sub, rem) = parse_git_section_header(&hdr_buf)?;
            if !rem.is_empty() {
                return Err(());
            }
            has_section = true;
            section_kind = if !has_sub && sec_name.eq_ignore_ascii_case("core") {
                1
            } else if !has_sub && sec_name.eq_ignore_ascii_case("extensions") {
                2
            } else {
                0
            };
            continue;
        }
        // Variable declaration — must appear inside a section and key must lie on ONE physical line!
        if !has_section {
            return Err(());
        }
        let mut key = String::new();
        while let Some(&c) = chars.peek() {
            if matches!(c, ' ' | '\t' | '=' | '\r' | '\n' | '#' | ';') {
                break;
            }
            key.push(c);
            chars.next();
        }
        if !is_valid_git_var_name(&key) {
            return Err(());
        }
        while let Some(&c) = chars.peek() {
            if c == ' ' || c == '\t' {
                chars.next();
            } else {
                break;
            }
        }
        match chars.peek().copied() {
            Some('=') => {
                chars.next();
                let val = parse_git_config_value_stream(&mut chars)?;
                if section_kind == 1 {
                    if key.eq_ignore_ascii_case("bare") {
                        bare = Some(parse_git_config_bool(&val)?);
                    } else if key.eq_ignore_ascii_case("worktree") {
                        if val.is_empty() {
                            ambiguous_wt = true;
                            continue;
                        }
                        let wp = Path::new(&val);
                        let resolved = if wp.is_absolute() {
                            wp.to_path_buf()
                        } else {
                            worktree_base_dir.join(wp)
                        };
                        let canon = std::fs::canonicalize(&resolved).ok();
                        match &found {
                            None => found = Some((resolved, canon)),
                            Some((prev_raw, prev_canon)) => {
                                let same = match (prev_canon, &canon) {
                                    (Some(a), Some(b)) => a == b,
                                    _ => prev_raw == &resolved,
                                };
                                if !same {
                                    ambiguous_wt = true;
                                }
                            }
                        }
                    }
                } else if section_kind == 2 && key.eq_ignore_ascii_case("worktreeconfig") {
                    worktree_config_ext = Some(parse_git_config_bool(&val)?);
                }
            }
            Some('\n') => {
                chars.next();
                if section_kind == 1 && key.eq_ignore_ascii_case("bare") {
                    bare = Some(true);
                } else if section_kind == 2 && key.eq_ignore_ascii_case("worktreeconfig") {
                    worktree_config_ext = Some(true);
                }
            }
            Some('\r') => {
                chars.next();
                if chars.peek() == Some(&'\n') {
                    chars.next();
                } else {
                    return Err(());
                }
                if section_kind == 1 && key.eq_ignore_ascii_case("bare") {
                    bare = Some(true);
                } else if section_kind == 2 && key.eq_ignore_ascii_case("worktreeconfig") {
                    worktree_config_ext = Some(true);
                }
            }
            None => {
                if section_kind == 1 && key.eq_ignore_ascii_case("bare") {
                    bare = Some(true);
                } else if section_kind == 2 && key.eq_ignore_ascii_case("worktreeconfig") {
                    worktree_config_ext = Some(true);
                }
            }
            // M46-02: Valueless declarations MUST terminate at physical EOL or EOF — inline
            // comments (`x #comment`, `x;comment`) or trailing tokens (`bare true`) fail closed!
            Some(_) => return Err(()),
        }
    }
    let worktree = if ambiguous_wt {
        CoreWorktreeConfig::Ambiguous
    } else if let Some((p, _)) = found {
        CoreWorktreeConfig::Unique(p)
    } else {
        CoreWorktreeConfig::None
    };
    Ok(ParsedGitConfigFile {
        worktree,
        bare,
        worktree_config_ext,
    })
}

/// M47-03: Centralized effective Git configuration resolver shared uniformly across main
/// worktrees (`.git/`), separate-git-dir checkouts, and linked worktrees (`commondir` + `gitdir`):
/// - Always parses `$GIT_COMMON_DIR/config` (failing closed on malformed/unreadable config).
/// - When `extensions.worktreeConfig = true`, ALWAYS parses `$GIT_DIR/config.worktree` and applies
///   its `core.bare` and `core.worktree` overrides uniformly (for main, separate, AND linked!).
/// - For linked worktrees (`is_linked == true`), a bare common repo is non-bare unless overridden
///   in `config.worktree` or a non-standard `$GIT_DIR/config`.
fn resolve_effective_git_config(
    common_dir: &Path,
    worktree_git_dir: &Path,
    is_linked: bool,
) -> std::result::Result<(CoreWorktreeConfig, bool), ()> {
    let common_cfg = parse_git_config_file(&common_dir.join("config"), common_dir)?;
    let wt_override = if common_cfg.worktree_config_ext == Some(true) {
        Some(parse_git_config_file(
            &worktree_git_dir.join("config.worktree"),
            worktree_git_dir,
        )?)
    } else {
        None
    };

    let mut is_bare = if is_linked {
        wt_override
            .as_ref()
            .and_then(|o| o.bare)
            .unwrap_or(false)
    } else {
        wt_override
            .as_ref()
            .and_then(|o| o.bare)
            .or(common_cfg.bare)
            .unwrap_or(false)
    };

    let common_wt_ambiguous = matches!(common_cfg.worktree, CoreWorktreeConfig::Ambiguous);
    let mut worktree = match wt_override.map(|o| o.worktree) {
        Some(CoreWorktreeConfig::Ambiguous) => CoreWorktreeConfig::Ambiguous,
        Some(CoreWorktreeConfig::Unique(p)) => CoreWorktreeConfig::Unique(p),
        Some(CoreWorktreeConfig::None) | None => {
            if is_linked {
                CoreWorktreeConfig::None
            } else {
                common_cfg.worktree
            }
        }
    };

    // For linked worktrees where `common_dir != worktree_git_dir`, also validate any non-standard
    // `$GIT_DIR/config` file if present (NotFound -> clean defaults).
    if is_linked && common_dir != worktree_git_dir {
        let local_cfg = parse_git_config_file(&worktree_git_dir.join("config"), worktree_git_dir)?;
        if local_cfg.bare == Some(true) {
            is_bare = true;
        }
        if matches!(local_cfg.worktree, CoreWorktreeConfig::Ambiguous) {
            worktree = CoreWorktreeConfig::Ambiguous;
        }
    } else if is_linked && common_dir == worktree_git_dir {
        if common_cfg.bare == Some(true) {
            is_bare = true;
        }
        if common_wt_ambiguous {
            worktree = CoreWorktreeConfig::Ambiguous;
        }
    }

    Ok((worktree, is_bare))
}

/// M42-03 + M43-02: Resolves `$GIT_COMMON_DIR` from `<git_dir>/commondir` if present:
/// - `Ok(Some(common_dir))` when `commondir` exists and passes strict non-redirected validation
/// - `Ok(None)` ONLY when `commondir` genuinely does not exist (`ErrorKind::NotFound`)
/// - `Err(())` on ANY metadata/I/O error, symlink/junction redirect, or missing `objects/` dir!
fn resolve_validated_git_common_dir(git_dir: &Path) -> std::result::Result<Option<PathBuf>, ()> {
    let commondir_file = git_dir.join("commondir");
    match commondir_file.symlink_metadata() {
        Ok(meta) => {
            if !meta.is_file() || !path_resolves_without_leaf_redirect(&commondir_file) {
                return Err(());
            }
            let raw = std::fs::read_to_string(&commondir_file).map_err(|_| ())?;
            let first = raw.lines().next().map(str::trim).filter(|s| !s.is_empty()).ok_or(())?;
            let common_p = Path::new(first);
            let resolved_common = if common_p.is_absolute() {
                common_p.to_path_buf()
            } else {
                git_dir.join(common_p)
            };
            let common_objects = resolved_common.join("objects");
            if path_resolves_without_leaf_redirect(&resolved_common)
                && common_objects.is_dir()
                && path_resolves_without_leaf_redirect(&common_objects)
            {
                Ok(Some(resolved_common))
            } else {
                Err(())
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

/// CL-L39-02 + M39-04 + M41-04: Validates directory `.git` entries, enforcing ownership when `.git`
/// is a symlink so `/A/.git -> /B/.git` cannot hijack another checkout's main Git directory, AND
/// failing closed on bare repositories or unreadable Git config!
fn validate_git_dir_entry(checkout_root: &Path, dot_git: &Path) -> bool {
    if !is_valid_git_admin_dir(dot_git) {
        return false;
    }
    let (Ok(canon_git), Ok(canon_root)) = (
        std::fs::canonicalize(dot_git),
        std::fs::canonicalize(checkout_root),
    ) else {
        return false;
    };
    let Ok(common_dir_opt) = resolve_validated_git_common_dir(&canon_git) else {
        return false;
    };
    let effective_common = common_dir_opt.as_deref().unwrap_or(&canon_git);
    let Ok((wt_cfg, is_bare)) =
        resolve_effective_git_config(effective_common, &canon_git, false)
    else {
        return false;
    };
    if is_bare {
        return false;
    }
    if canon_git.parent() == Some(canon_root.as_path()) {
        return match wt_cfg {
            CoreWorktreeConfig::None => true,
            CoreWorktreeConfig::Unique(cfg_wt) => std::fs::canonicalize(&cfg_wt)
                .map(|actual| actual == canon_root)
                .unwrap_or(false),
            CoreWorktreeConfig::Ambiguous => false,
        };
    }
    match wt_cfg {
        CoreWorktreeConfig::Unique(cfg_wt) => std::fs::canonicalize(&cfg_wt)
            .map(|actual| actual == canon_root)
            .unwrap_or(false),
        CoreWorktreeConfig::None | CoreWorktreeConfig::Ambiguous => false,
    }
}

/// M37-01 + M38-04 + M41-03 + M42-03: Validates that `git_dir` contains real Git administrative
/// structure:
/// - Must be an existing directory with a syntactically valid `HEAD` file (`ref: refs/...` or SHA)
/// - Whenever `commondir` exists, it MUST be validated FIRST (local `objects/` NEVER short-circuits
///   a redirected or malformed `commondir`!): non-redirected regular file resolving to a
///   non-redirected directory containing a non-redirected `objects/` dir!
/// - Only when `commondir` is absent: requires non-redirected `objects/` directory directly.
fn is_valid_git_admin_dir(git_dir: &Path) -> bool {
    if !git_dir.is_dir() {
        return false;
    }
    let head_file = git_dir.join("HEAD");
    if !head_file.is_file() {
        return false;
    }
    let Ok(head_raw) = std::fs::read_to_string(&head_file) else {
        return false;
    };
    if !is_valid_git_head_content(&head_raw) {
        return false;
    }
    match resolve_validated_git_common_dir(git_dir) {
        Ok(Some(_)) => return true,
        Err(()) => return false,
        Ok(None) => {}
    }
    let local_objects = git_dir.join("objects");
    local_objects.is_dir() && path_resolves_without_leaf_redirect(&local_objects)
}

/// M37-01 + M38-04 + M41-03 + M41-04 + M42-04 + M43-02 + CL-L38-04: Validates a `.git` gitdir
/// pointer file AND enforces checkout ownership, effective Git config integrity (`$GIT_COMMON_DIR/config`
/// + optional `$GIT_DIR/config.worktree` when `extensions.worktreeConfig = true`), and bare-repository
/// rejection across BOTH linked worktrees (`commondir` + `gitdir` back-pointer) AND separate-git-dir pointers!
fn validate_linked_gitdir_file(worktree_root: &Path, dot_git_file: &Path) -> bool {
    // M40-04: Reject symlinked `.git` files so `/Fake/.git -> /Real/.git` can never satisfy
    // canonicalized back-pointer ownership checks!
    if !path_resolves_without_leaf_redirect(dot_git_file) {
        return false;
    }
    let Ok(raw) = std::fs::read_to_string(dot_git_file) else {
        return false;
    };
    let Some(first) = raw.lines().next().map(str::trim) else {
        return false;
    };
    let Some(target) = first.strip_prefix("gitdir:").map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let target_path = Path::new(target);
    let resolved = if target_path.is_absolute() {
        target_path.to_path_buf()
    } else {
        worktree_root.join(target_path)
    };
    // M41-03: Reject symlink/junction administrative directories BEFORE inspecting contents!
    if !path_resolves_without_leaf_redirect(&resolved) {
        return false;
    }
    if !is_valid_git_admin_dir(&resolved) {
        return false;
    }
    let Ok(common_dir_opt) = resolve_validated_git_common_dir(&resolved) else {
        return false;
    };
    // Case A: Linked worktree admin dir (`commondir` or `gitdir` back-pointer must reference THIS
    // non-symlink checkout `.git` file!).
    let back_ptr_file = resolved.join("gitdir");
    let has_back_ptr = match back_ptr_file.symlink_metadata() {
        Ok(m) => {
            if !m.is_file() || !path_resolves_without_leaf_redirect(&back_ptr_file) {
                return false;
            }
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => return false,
    };
    if common_dir_opt.is_some() || has_back_ptr {
        // M43-02 + M47-03: Use centralized effective Git config resolution across common config,
        // `extensions.worktreeConfig` + `config.worktree`, and any non-standard `$GIT_DIR/config`!
        let effective_common = common_dir_opt.as_deref().unwrap_or(&resolved);
        let Ok((wt_cfg, is_bare)) =
            resolve_effective_git_config(effective_common, &resolved, true)
        else {
            return false;
        };
        if is_bare {
            return false;
        }
        match wt_cfg {
            CoreWorktreeConfig::Ambiguous => return false,
            CoreWorktreeConfig::Unique(cfg_wt) => {
                let (Ok(expected_wt), Ok(actual_wt)) = (
                    std::fs::canonicalize(worktree_root),
                    std::fs::canonicalize(&cfg_wt),
                ) else {
                    return false;
                };
                if actual_wt != expected_wt {
                    return false;
                }
            }
            CoreWorktreeConfig::None => {}
        }
        if !has_back_ptr {
            return false;
        }
        let Ok(back_raw) = std::fs::read_to_string(&back_ptr_file) else {
            return false;
        };
        let Some(back_first) = back_raw.lines().next().map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        let bp = Path::new(back_first);
        let resolved_back = if bp.is_absolute() {
            bp.to_path_buf()
        } else {
            resolved.join(bp)
        };
        let (Ok(expected_canon), Ok(actual_canon)) = (
            std::fs::canonicalize(dot_git_file),
            std::fs::canonicalize(&resolved_back),
        ) else {
            return false;
        };
        return actual_canon == expected_canon;
    }
    // Case B (M38-04 + M39-04 + M40-04 + M41-04 + M42-04 + M47-03 + CL-L38-04):
    // Separate-git-dir / submodule pointer (no `commondir` and no `gitdir` back-pointer).
    let Ok((wt_cfg, is_bare)) = resolve_effective_git_config(&resolved, &resolved, false) else {
        return false;
    };
    if is_bare {
        return false;
    }
    // - If `[core] worktree` is configured, it MUST uniquely resolve back to `worktree_root`.
    // - If `[core] worktree` is absent (e.g. `git init --separate-git-dir=/path/sep.git`), allow
    //   ONLY genuine non-bare separate git directories (NOT another checkout's main `.git` dir and
    //   NOT inside another checkout's `.git/` admin tree!).
    match wt_cfg {
        CoreWorktreeConfig::Unique(cfg_wt) => {
            let (Ok(expected_wt), Ok(actual_wt)) = (
                std::fs::canonicalize(worktree_root),
                std::fs::canonicalize(&cfg_wt),
            ) else {
                return false;
            };
            actual_wt == expected_wt
        }
        CoreWorktreeConfig::Ambiguous => false,
        CoreWorktreeConfig::None => {
            let Ok(canon_git) = std::fs::canonicalize(&resolved) else {
                return false;
            };
            let touches_dot_git_dir = canon_git
                .components()
                .any(|c| c.as_os_str() == std::ffi::OsStr::new(".git"));
            !touches_dot_git_dir
        }
    }
}

/// H34-01 + M38-04: Distinguishes healthy Git checkouts & confirmed non-Git directories from
/// missing paths, malformed `.git` metadata anywhere on disk, and invalidated worktrees!
pub fn validate_checkout_git_integrity(path: &Path) -> bool {
    if !path.is_absolute() || !path.is_dir() {
        return false;
    }
    matches!(
        inspect_git_checkout_state(path),
        GitCheckoutState::ValidGitRoot(_) | GitCheckoutState::ConfirmedNonGit
    )
}

/// H17-05 + H32-01 + H33-02 + M38-04 + M39-04 + CL-L39-02: Fast, subprocess-free tri-state
/// checkout classifier returning `ValidGitRoot(root)`, `ConfirmedNonGit` (ONLY when traversal
/// genuinely reached the filesystem root!), `MalformedGit`, or `Missing`!
pub fn inspect_git_checkout_state(path: &Path) -> GitCheckoutState {
    if !path.exists() {
        return GitCheckoutState::Missing;
    }
    let start_dir = if path.is_file() {
        match path.parent() {
            Some(p) => p.to_path_buf(),
            None => return GitCheckoutState::Missing,
        }
    } else {
        path.to_path_buf()
    };
    let mut cur = start_dir;
    let mut reached_root = false;
    for step in 0..256 {
        if step > 0 && is_worktree_container_dir(&cur) {
            return GitCheckoutState::MalformedGit;
        }
        let dot_git = cur.join(".git");
        // M44-02: Distinguish genuine `NotFound` from metadata/permission errors at outer `.git`!
        match dot_git.symlink_metadata() {
            Ok(_) => {
                let valid_marker = if dot_git.is_dir() {
                    validate_git_dir_entry(&cur, &dot_git)
                } else if dot_git.is_file() {
                    validate_linked_gitdir_file(&cur, &dot_git)
                } else {
                    false
                };
                if !valid_marker {
                    return GitCheckoutState::MalformedGit;
                }
                if step > 0 && !path.exists() {
                    return GitCheckoutState::MalformedGit;
                }
                return GitCheckoutState::ValidGitRoot(cur);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return GitCheckoutState::MalformedGit,
        }
        if !cur.pop() {
            reached_root = true;
            break;
        }
    }
    if !reached_root || is_inside_worktree_container(path) {
        return GitCheckoutState::MalformedGit;
    }
    GitCheckoutState::ConfirmedNonGit
}

/// H17-05 + H32-01 + H33-02 + M38-04: Returns the intact Git root directory ONLY when
/// `inspect_git_checkout_state(path)` yields `ValidGitRoot(root)`.
pub fn resolve_git_toplevel_path(path: &Path) -> Option<PathBuf> {
    match inspect_git_checkout_state(path) {
        GitCheckoutState::ValidGitRoot(root) => Some(root),
        GitCheckoutState::ConfirmedNonGit
        | GitCheckoutState::MalformedGit
        | GitCheckoutState::Missing => None,
    }
}

fn toggle_ascii_case(s: &str) -> Option<String> {
    let mut has_ascii_alpha = false;
    let toggled: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() {
                has_ascii_alpha = true;
                c.to_ascii_uppercase()
            } else if c.is_ascii_uppercase() {
                has_ascii_alpha = true;
                c.to_ascii_lowercase()
            } else {
                c
            }
        })
        .collect();
    if has_ascii_alpha { Some(toggled) } else { None }
}

fn path_is_case_insensitive_with_root(path: &Path, known_git_root: Option<&Path>) -> bool {
    let mut cur = if path.is_file() {
        path.parent().unwrap_or(path).to_path_buf()
    } else {
        path.to_path_buf()
    };
    for _ in 0..8 {
        if cur.is_dir() {
            break;
        }
        if !cur.pop() {
            return cfg!(any(windows, target_os = "macos"));
        }
    }
    if !cur.is_dir() {
        return cfg!(any(windows, target_os = "macos"));
    }
    let root_owned;
    let root = match known_git_root {
        Some(r) => r,
        None => {
            root_owned = resolve_git_toplevel_path(&cur).unwrap_or_else(|| cur.clone());
            &root_owned
        }
    };
    let dot_git = root.join(".git");
    if dot_git.exists() {
        let upper = root.join(".GIT");
        if !upper.exists() {
            return false;
        }
        if let (Ok(c1), Ok(c2)) = (std::fs::canonicalize(&dot_git), std::fs::canonicalize(&upper)) {
            return c1 == c2;
        }
    }
    if let (Some(parent), Some(fname)) = (cur.parent(), cur.file_name().and_then(|s| s.to_str())) {
        if let Some(alt_name) = toggle_ascii_case(fname) {
            let alt_path = parent.join(&alt_name);
            if !alt_path.exists() {
                return false;
            }
            if let (Ok(c1), Ok(c2)) = (std::fs::canonicalize(&cur), std::fs::canonicalize(&alt_path)) {
                return c1 == c2;
            }
        }
    }
    cfg!(any(windows, target_os = "macos"))
}

/// L22-02 + L23-02: Zero-write probe checking whether `path` resides on a case-insensitive
/// filesystem. Probes `.git` vs `.GIT` first, then the directory's own toggled-case basename
/// inside its parent (handles case-sensitive APFS on macOS and per-dir case-sensitive NTFS on
/// Windows!), falling back to OS default (`Windows`/`macOS` => true, Unix => false).
pub(crate) fn path_is_case_insensitive(path: &Path) -> bool {
    path_is_case_insensitive_with_root(path, None)
}

/// H16-04 + H17-05 + L23-02 + M29-02 + M30-01: Canonical checkout identity preserving exact case
/// on case-sensitive filesystems while folding ASCII case on case-insensitive filesystems, AND
/// preserving native POSIX bytes (both literal backslashes AND leading/trailing spaces!) so
/// distinct checkouts (`/repos/global`, `/repos/global `, and `/repos\global`) NEVER collide!
pub fn canonical_repo_key_with_case(raw: &str, case_insensitive: bool) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }
    let is_posix_abs = raw.starts_with('/') && !raw.starts_with("//?/");
    let canon_path = if is_posix_abs && cfg!(windows) {
        PathBuf::from(raw)
    } else {
        std::fs::canonicalize(raw).unwrap_or_else(|_| PathBuf::from(raw))
    };
    let checkout_root = if is_posix_abs && cfg!(windows) {
        canon_path
    } else {
        resolve_git_toplevel_path(&canon_path)
            .and_then(|root| std::fs::canonicalize(&root).ok().or(Some(root)))
            .unwrap_or(canon_path)
    };
    format_resolved_checkout_path(&checkout_root, is_posix_abs, case_insensitive)
}

/// H16-04 + H17-05 + L23-02 + M30-01: Single canonical checkout identity shared across collision
/// radar (`insights.rs`), orchestrator (`orchestrator.rs`), Agora (`agora.rs`), and watchdog.
/// Subdirectories of a Git checkout resolve to their canonical Git toplevel root, preserving
/// native path bytes and exact case whenever the underlying filesystem is case-sensitive.
pub fn canonical_repo_key(raw: &str) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }
    let is_posix_abs = raw.starts_with('/') && !raw.starts_with("//?/");
    let ci = if is_posix_abs && cfg!(windows) {
        false
    } else {
        let p = Path::new(raw);
        if p.exists() {
            path_is_case_insensitive(p)
        } else {
            cfg!(any(windows, target_os = "macos"))
        }
    };
    canonical_repo_key_with_case(raw, ci)
}

fn is_iso_date_segment(seg: &str) -> bool {
    let b = seg.as_bytes();
    if b.len() == 10 && b[4] == b'-' && b[7] == b'-' {
        return b[..4].iter().all(|c| c.is_ascii_digit())
            && b[5..7].iter().all(|c| c.is_ascii_digit())
            && b[8..10].iter().all(|c| c.is_ascii_digit());
    }
    if b.len() == 8 {
        return b.iter().all(|c| c.is_ascii_digit())
            && (seg.starts_with("19") || seg.starts_with("20"));
    }
    false
}

fn canonical_ai_tool_segment(seg: &str) -> Option<&'static str> {
    match seg.trim().to_ascii_lowercase().as_str() {
        "codex" => Some("Codex"),
        "claude" => Some("Claude"),
        "antigravity" => Some("Antigravity"),
        "gemini" => Some("Gemini"),
        "cursor" => Some("Cursor"),
        _ => None,
    }
}

fn is_generic_subfolder(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "web" | "frontend" | "backend" | "client" | "server" | "app" | "src"
    )
}

fn is_skip_ancestor_segment(seg: &str) -> bool {
    let trimmed = seg.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return true;
    }
    // Skip Windows drive roots like "C:" or "D:"
    if trimmed.len() == 2
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':'
    {
        return true;
    }
    if is_iso_date_segment(trimmed) {
        return true;
    }
    matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "users"
            | "home"
            | "documents"
            | "desktop"
            | "downloads"
            | "dev"
            | "projects"
            | "repos"
            | "code"
            | "work"
            | "workspace"
            | "scratch"
            | "tmp"
            | "temp"
            | "ai-storage"
            | "outfight"
    )
}

/// Returns true when a raw project label is empty, overly short/cryptic (e.g. "v"),
/// an ISO date, a temporary smoke folder, or a generic container directory name.
pub fn is_cryptic_or_generic_project_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.chars().count() <= 2 {
        return true;
    }
    if !trimmed.chars().any(|c| c.is_alphanumeric()) {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "global"
            | "sessões gerais"
            | "sessoes gerais"
            | "general sessions"
            | "web"
            | "frontend"
            | "backend"
            | "client"
            | "server"
            | "app"
            | "src"
            | "work"
            | "workspace"
            | "repo"
            | "project"
            | "tmp"
            | "temp"
            | "scratch"
            | "test"
            | "tests"
            | "dev"
            | "code"
            | "main"
            | "master"
            | "dist"
            | "build"
            | "out"
            | "outputs"
            | "new"
    ) {
        return true;
    }
    if is_iso_date_segment(trimmed) {
        return true;
    }
    is_ephemeral_scratch_name(&lower)
}

/// Returns true when a folder/project label is an ephemeral smoke-test or temp scratch identifier
/// (e.g. `eq_smoke_*`, `smoke_wo_*`, `equinox_test_*`, `tmp_*`).
pub fn is_ephemeral_scratch_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.starts_with("eq_smoke_")
        || lower.starts_with("smoke_wo_")
        || lower.starts_with("equinox_smoke_")
        || lower.starts_with("equinox_test_")
        || lower.starts_with("equinox_sched_")
        || lower.starts_with("equinox_wo_")
        || lower.starts_with("tmp_")
        || lower.starts_with("temp_")
        || lower == "scratch · smoke test"
}

/// Returns true when `repo_path` points to an ephemeral scratch, OS temp, isolated worktree,
/// or smoke-test directory that should NEVER be promoted as a real user Project in Agora.
pub fn is_ephemeral_scratch_repo(repo_path: &str) -> bool {
    let norm = repo_path
        .trim()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase();
    if norm.is_empty() {
        return false;
    }
    if norm.contains("/ai-storage/scratch/")
        || norm.ends_with("/ai-storage/scratch")
        || norm.contains("/scratch/")
        || norm.ends_with("/scratch")
        || norm.contains("/appdata/local/temp/")
        || norm.starts_with("/tmp/")
        || norm == "/tmp"
        || norm.starts_with("/private/tmp/")
        || norm.starts_with("/var/folders/")
        || norm.contains("/.equinox/worktrees/")
        || norm.contains("/ai-storage/equinox/worktrees/")
    {
        return true;
    }
    norm.rsplit('/')
        .next()
        .is_some_and(is_ephemeral_scratch_name)
}

fn parse_toml_name_value(content: &str, section: Option<&str>) -> Option<String> {
    let mut in_section = section.is_none();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if let Some(target) = section {
                in_section = line.eq_ignore_ascii_case(target);
            } else {
                in_section = false;
            }
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some(rest) = line.strip_prefix("name") {
            let rest = rest.trim_start();
            if let Some(val_part) = rest.strip_prefix('=') {
                let val_part = val_part.trim();
                let quote = val_part.chars().next()?;
                if quote == '"' || quote == '\'' {
                    let inner = &val_part[1..];
                    let end = inner.find(quote)?;
                    let candidate = inner[..end].trim();
                    if !candidate.is_empty() {
                        return Some(candidate.to_string());
                    }
                }
            }
        }
    }
    None
}

fn manifest_project_name(dir: &Path) -> Option<String> {
    // 1. Cargo.toml ([package] name = "...")
    if let Ok(text) = std::fs::read_to_string(dir.join("Cargo.toml")) {
        if let Some(name) = parse_toml_name_value(&text, Some("[package]")) {
            if !is_cryptic_or_generic_project_name(&name) {
                return Some(name);
            }
        }
    }
    // 2. package.json ("name": "...", stripping @scope/)
    if let Ok(text) = std::fs::read_to_string(dir.join("package.json")) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(raw) = val.get("name").and_then(|v| v.as_str()) {
                let stripped = raw
                    .trim()
                    .rsplit('/')
                    .next()
                    .unwrap_or(raw.trim())
                    .trim();
                if !is_cryptic_or_generic_project_name(stripped) {
                    return Some(stripped.to_string());
                }
            }
        }
    }
    // 3. pyproject.toml (name = "..." under [project] or [tool.poetry])
    if let Ok(text) = std::fs::read_to_string(dir.join("pyproject.toml")) {
        for sec in ["[project]", "[tool.poetry]"] {
            if let Some(name) = parse_toml_name_value(&text, Some(sec)) {
                if !is_cryptic_or_generic_project_name(&name) {
                    return Some(name);
                }
            }
        }
    }
    // 4. project.godot (config/name="...")
    if let Ok(text) = std::fs::read_to_string(dir.join("project.godot")) {
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if let Some(rest) = line.strip_prefix("config/name=") {
                let trimmed = rest.trim().trim_matches('"').trim();
                if !is_cryptic_or_generic_project_name(trimmed) {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    // 5. .git/config (url = .../<repo>(.git)?)
    if let Ok(text) = std::fs::read_to_string(dir.join(".git").join("config")) {
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if let Some(rest) = line.strip_prefix("url") {
                let rest = rest.trim_start();
                if let Some(url) = rest.strip_prefix('=') {
                    let u = url.trim().trim_end_matches('/').trim_end_matches(".git");
                    if let Some(repo) = u.rsplit(['/', ':']).next() {
                        let repo = repo.trim();
                        if !is_cryptic_or_generic_project_name(repo) {
                            return Some(repo.to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

/// Resolves a human-readable project label from a raw name and optional repo path.
/// Avoids cryptic single-letter labels (e.g. "v"), generic subfolder names ("web"),
/// and smoke-test directory hashes while performing only O(1) manifest lookups.
pub fn human_project_name(raw: &str, repo_path: Option<&str>) -> String {
    let trimmed = raw.trim();
    if !trimmed.is_empty() && !is_cryptic_or_generic_project_name(trimmed) {
        return trimmed.to_string();
    }

    if let Some(rp) = repo_path {
        let cleaned_rp = rp.trim().trim_end_matches(['/', '\\']);
        let parts: Vec<&str> = cleaned_rp
            .split(['/', '\\'])
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
        if let Some(&leaf) = parts.last() {
            let leaf_lower = leaf.to_ascii_lowercase();
            if leaf_lower.starts_with("eq_smoke_")
                || leaf_lower.starts_with("smoke_wo_")
                || leaf_lower.starts_with("equinox_smoke_")
            {
                return "Scratch · Smoke test".to_string();
            }

            if !is_generic_subfolder(leaf) {
                let p = Path::new(rp);
                if p.is_dir() {
                    if let Some(found) = manifest_project_name(p) {
                        return found;
                    }
                }
            }

            // Date-bucketed AI workspace pattern: [..., tool, YYYY-MM-DD, leaf]
            if parts.len() >= 3 {
                let date_seg = parts[parts.len() - 2];
                let tool_seg = parts[parts.len() - 3];
                if is_iso_date_segment(date_seg) {
                    if let Some(tool) = canonical_ai_tool_segment(tool_seg) {
                        return format!("{tool} · {date_seg} ({leaf})");
                    }
                }
            }

            // Walk backwards through ancestors skipping OS/root/generic container names
            // and the username immediately after Users/home.
            let mut ancestor: Option<&str> = None;
            for idx in (0..parts.len().saturating_sub(1)).rev() {
                let seg = parts[idx];
                if idx > 0 {
                    let prev = parts[idx - 1].to_ascii_lowercase();
                    if prev == "users" || prev == "home" {
                        continue;
                    }
                }
                if is_skip_ancestor_segment(seg) {
                    continue;
                }
                ancestor = Some(seg);
                break;
            }

            if let Some(anc) = ancestor {
                if is_generic_subfolder(leaf) {
                    return anc.to_string();
                }
                if leaf.chars().count() <= 2 {
                    return format!("{anc} ({leaf})");
                }
                if !is_cryptic_or_generic_project_name(leaf) {
                    return leaf.to_string();
                }
                return anc.to_string();
            }

            if !is_cryptic_or_generic_project_name(leaf) {
                return leaf.to_string();
            }
        }
    }

    "Sessões gerais".to_string()
}

/// M20-03 + M21-02 + L22-01: Authoritative Git porcelain v1 XY status code validator matching the
/// documented `git-status(1)` Short Format table (exactly 36 valid combinations, 65,500 rejected).
pub(crate) fn is_valid_porcelain_v1_xy(x: u8, y: u8) -> bool {
    matches!(
        (x, y),
        (b'?', b'?')
            | (b'!', b'!')
            | (b'D', b'D')
            | (b'A', b'U')
            | (b'U', b'D')
            | (b'U', b'A')
            | (b'D', b'U')
            | (b'A', b'A')
            | (b'U', b'U')
            | (b'D', b' ')
    ) || (x == b' ' && matches!(y, b'M' | b'T' | b'A' | b'D' | b'R' | b'C'))
        || (matches!(x, b'M' | b'T' | b'A' | b'R' | b'C')
            && matches!(y, b' ' | b'M' | b'T' | b'D'))
}

/// H17-02 + H17-05 + H18-02 + C17-CL-L02: Strictly parses `git status --porcelain=v1 -z -uall`
/// NUL-delimited output preserving EXACT Git path identity (fails closed on non-UTF-8 paths instead
/// of lossy replacement, NEVER trims leading/trailing whitespace, NEVER rewrites literal backslashes,
/// and properly consumes the trailing source-path token on rename `R` and copy `C` records).
pub fn parse_git_porcelain_z(stdout: &[u8]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut i = 0usize;
    while i < stdout.len() {
        let Some(rel_nul) = stdout[i..].iter().position(|&b| b == 0) else {
            anyhow::bail!("Truncated NUL-delimited record in git status -z output");
        };
        let entry = &stdout[i..i + rel_nul];
        i += rel_nul + 1;
        if entry.len() < 4 || entry[2] != b' ' {
            anyhow::bail!(
                "Malformed record in git status -z output (len={}, valid_sep={})",
                entry.len(),
                entry.get(2) == Some(&b' ')
            );
        }
        let x = entry[0];
        let y = entry[1];
        if !is_valid_porcelain_v1_xy(x, y) {
            anyhow::bail!(
                "Invalid git status -z porcelain code ({:#04x}, {:#04x})",
                x,
                y
            );
        }
        let path_str = std::str::from_utf8(&entry[3..])
            .context("Non-UTF-8 path encountered in git status -z output (cannot safely represent path identity)")?
            .to_string();
        if !path_str.is_empty() && seen.insert(path_str.clone()) {
            out.push(path_str);
        }
        // M19-01: In `-z` porcelain v1 format, rename (`R`) and copy (`C`) entries emit a second
        // NUL-terminated token containing the original path; strictly validate UTF-8 and non-empty
        // identity instead of blindly skipping past raw bytes!
        if x == b'R' || x == b'C' || y == b'R' || y == b'C' {
            if let Some(orig_nul) = stdout[i..].iter().position(|&b| b == 0) {
                let orig_bytes = &stdout[i..i + orig_nul];
                let orig_str = std::str::from_utf8(orig_bytes).context(
                    "Non-UTF-8 rename/copy source path in git status -z output (cannot safely represent path identity)",
                )?;
                if orig_str.is_empty() {
                    anyhow::bail!("Empty rename/copy source path in git status -z output");
                }
                i += orig_nul + 1;
            } else {
                anyhow::bail!("Truncated rename/copy source record in git status -z output");
            }
        }
    }
    Ok(out)
}

/// H17-05: Runs `git status --porcelain=v1 -z -uall` and returns all observed dirty/untracked
/// repo-relative paths without silent truncation (for telemetry & collision radar).
pub fn collect_git_dirty_paths_z_all(dir: &Path) -> Result<Vec<String>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["status", "--porcelain=v1", "-z", "-uall"])
        .output()
        .with_context(|| format!("Failed executing git status -z in {}", dir.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("git status --porcelain=v1 -z -uall failed: {}", stderr.trim());
    }
    parse_git_porcelain_z(&out.stdout)
}

/// H17-02 + H17-05: Runs `git status --porcelain=v1 -z -uall` and fails closed when Git fails
/// or when dirty file count exceeds `max_files` (ZERO silent truncation!).
pub fn collect_git_dirty_paths_z(dir: &Path, max_files: usize) -> Result<Vec<String>> {
    let paths = collect_git_dirty_paths_z_all(dir)?;
    if paths.len() > max_files {
        anyhow::bail!(
            "Dirty file discovery exceeded safety limit ({} > {max_files} files)",
            paths.len()
        );
    }
    Ok(paths)
}

/// M17-06: Acquires an OS-enforced exclusive interprocess advisory lock on `lock_path` for the
/// duration of `f` (`LockFileEx` on Windows, `flock(LOCK_EX)` on Unix), automatically released
/// by the kernel on handle close or process crash.
pub fn with_file_lock<T>(lock_path: &Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let lock_file = opts
        .open(lock_path)
        .with_context(|| format!("Failed opening interprocess lock {}", lock_path.display()))?;

    #[cfg(windows)]
    let _guard = {
        use std::os::windows::io::AsRawHandle;
        #[repr(C)]
        struct Overlapped {
            internal: usize,
            internal_high: usize,
            offset: u32,
            offset_high: u32,
            h_event: *mut std::ffi::c_void,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn LockFileEx(
                h_file: *mut std::ffi::c_void,
                dw_flags: u32,
                dw_reserved: u32,
                n_number_of_bytes_to_lock_low: u32,
                n_number_of_bytes_to_lock_high: u32,
                lp_overlapped: *mut Overlapped,
            ) -> i32;
            fn UnlockFileEx(
                h_file: *mut std::ffi::c_void,
                dw_reserved: u32,
                n_number_of_bytes_to_unlock_low: u32,
                n_number_of_bytes_to_unlock_high: u32,
                lp_overlapped: *mut Overlapped,
            ) -> i32;
        }
        const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x2;
        let handle = lock_file.as_raw_handle();
        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: std::ptr::null_mut(),
        };
        let ok = unsafe { LockFileEx(handle, LOCKFILE_EXCLUSIVE_LOCK, 0, 1, 0, &mut ov) };
        if ok == 0 {
            return Err(anyhow::anyhow!(
                "LockFileEx failed on {}: {}",
                lock_path.display(),
                std::io::Error::last_os_error()
            ));
        }
        struct WinLockGuard(std::fs::File);
        impl Drop for WinLockGuard {
            fn drop(&mut self) {
                let mut ov = Overlapped {
                    internal: 0,
                    internal_high: 0,
                    offset: 0,
                    offset_high: 0,
                    h_event: std::ptr::null_mut(),
                };
                unsafe {
                    UnlockFileEx(self.0.as_raw_handle(), 0, 1, 0, &mut ov);
                }
            }
        }
        WinLockGuard(lock_file)
    };

    #[cfg(unix)]
    let _guard = {
        use std::os::unix::io::AsRawFd;
        let fd = lock_file.as_raw_fd();
        loop {
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
            if rc == 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(anyhow::anyhow!(
                "flock(LOCK_EX) failed on {}: {err}",
                lock_path.display()
            ));
        }
        struct UnixLockGuard(std::fs::File);
        impl Drop for UnixLockGuard {
            fn drop(&mut self) {
                unsafe {
                    libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
                }
            }
        }
        UnixLockGuard(lock_file)
    };

    f()
}

/// M17-06: Locks the operational config file across processes (`config.toml.lock`).
/// In `cfg!(test)`, skips touching operational paths (tests use `with_file_lock` on temp paths).
pub fn with_config_file_lock<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    if cfg!(test) {
        return f();
    }
    let cfg_path = EquinoxConfig::config_path();
    let lock_path = cfg_path.with_extension("toml.lock");
    with_file_lock(&lock_path, f)
}

/// H16-03 + H17-06: Crash-safe same-directory atomic file replacement (`temp` + restrictive mode +
/// `sync_all` + atomic replace), guaranteeing operational config / cache files are NEVER left
/// truncated on write failure and NEVER widened past `0600` on Unix!
pub fn atomic_write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.toml");
    let tmp_name = format!(
        ".{fname}.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    );
    let tmp_path = parent.join(tmp_name);
    #[cfg(unix)]
    let target_mode: u32 = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .ok()
            .map(|m| (m.permissions().mode() & 0o777) & 0o600)
            .filter(|&m| (m & 0o200) != 0)
            .unwrap_or(0o600)
    };
    let write_res = (|| -> Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(target_mode);
        }
        let mut f = opts.open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(std::fs::Permissions::from_mode(target_mode))?;
        }
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn MoveFileExW(
                lp_existing_file_name: *const u16,
                lp_new_file_name: *const u16,
                dw_flags: u32,
            ) -> i32;
        }
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        let src_w: Vec<u16> = tmp_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let dst_w: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let ok = unsafe {
            MoveFileExW(
                src_w.as_ptr(),
                dst_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            let _ = std::fs::remove_file(&tmp_path);
            return Err(anyhow::anyhow!(
                "Atomic replace {} -> {} failed: {err}",
                tmp_path.display(),
                path.display()
            ));
        }
    }
    #[cfg(not(windows))]
    {
        if let Err(e) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e.into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycle18_porcelain_z_and_git_toplevel_checkout_grouping() {
        // H17-05 + H18-02 + C17-CL-L02: Strict NUL-delimited porcelain parser preserves leading spaces,
        // literal ` -> `, literal backslashes, and rejects invalid UTF-8 cleanly!
        let sample = b"R  src/new -> name.ts\0src/old.ts\0??  leading_space.ts\0M  plain -> arrow.md\0";
        let parsed = parse_git_porcelain_z(sample).unwrap();
        assert_eq!(
            parsed,
            vec![
                "src/new -> name.ts".to_string(),
                " leading_space.ts".to_string(),
                "plain -> arrow.md".to_string(),
            ]
        );
        let invalid_utf8 = b"M  bad_\xFF_file.rs\0";
        assert!(
            parse_git_porcelain_z(invalid_utf8).is_err(),
            "Non-UTF-8 Git path MUST fail closed instead of lossy replacement!"
        );
        // M19-01: Malformed records and non-UTF-8 rename/copy source paths MUST fail closed!
        assert!(
            parse_git_porcelain_z(b"BAD\0").is_err(),
            "Malformed git status -z record MUST return Err!"
        );
        assert!(
            parse_git_porcelain_z(b"M_missing_space.rs\0").is_err(),
            "Record without space separator at byte 2 MUST return Err!"
        );
        assert!(
            parse_git_porcelain_z(b"R  src/dst.rs\0src/bad_\xFF_src.rs\0").is_err(),
            "Rename with non-UTF-8 source path MUST fail closed!"
        );
        assert!(
            parse_git_porcelain_z(b"R  src/dst.rs\0\0").is_err(),
            "Rename with empty source path MUST fail closed!"
        );
        // M20-03 + M21-02 + L22-01: TRUE exhaustive 65,536-pair table-driven test against the
        // documented `git-status(1)` porcelain v1 XY status table (36 valid, 65,500 invalid)!
        const DOCUMENTED_VALID_XY: [(u8, u8); 36] = [
            // Untracked & ignored (2)
            (b'?', b'?'),
            (b'!', b'!'),
            // Unmerged conflicts (7)
            (b'D', b'D'),
            (b'A', b'U'),
            (b'U', b'D'),
            (b'U', b'A'),
            (b'D', b'U'),
            (b'A', b'A'),
            (b'U', b'U'),
            // Deleted in index (1)
            (b'D', b' '),
            // Unmodified in index, changed in worktree (6)
            (b' ', b'M'),
            (b' ', b'T'),
            (b' ', b'A'),
            (b' ', b'D'),
            (b' ', b'R'),
            (b' ', b'C'),
            // Modified/Type/Added/Renamed/Copied in index × {' ', M, T, D} (20)
            (b'M', b' '), (b'M', b'M'), (b'M', b'T'), (b'M', b'D'),
            (b'T', b' '), (b'T', b'M'), (b'T', b'T'), (b'T', b'D'),
            (b'A', b' '), (b'A', b'M'), (b'A', b'T'), (b'A', b'D'),
            (b'R', b' '), (b'R', b'M'), (b'R', b'T'), (b'R', b'D'),
            (b'C', b' '), (b'C', b'M'), (b'C', b'T'), (b'C', b'D'),
        ];
        let valid_set: std::collections::HashSet<(u8, u8)> = DOCUMENTED_VALID_XY.into_iter().collect();
        assert_eq!(valid_set.len(), 36);
        let mut accepted_count = 0usize;
        let mut rejected_count = 0usize;
        for x in 0u8..=255u8 {
            for y in 0u8..=255u8 {
                let expected = valid_set.contains(&(x, y));
                let actual = is_valid_porcelain_v1_xy(x, y);
                assert_eq!(
                    actual, expected,
                    "Mismatch for porcelain XY ({:#04x}, {:#04x})",
                    x, y
                );
                if actual {
                    accepted_count += 1;
                    let mut buf = vec![x, y, b' '];
                    buf.extend_from_slice(b"file.rs\0");
                    if x == b'R' || x == b'C' || y == b'R' || y == b'C' {
                        buf.extend_from_slice(b"orig.rs\0");
                    }
                    assert_eq!(
                        parse_git_porcelain_z(&buf).unwrap(),
                        vec!["file.rs".to_string()],
                        "Documented valid XY ({:?}, {:?}) must parse cleanly",
                        x as char,
                        y as char
                    );
                } else {
                    rejected_count += 1;
                }
            }
        }
        assert_eq!(accepted_count, 36);
        assert_eq!(rejected_count, 65_500);
        // Spot-check parser error path for tricky invalid pairs
        for bad in [
            b"ZZ file.rs\0".as_slice(),
            b"   file.rs\0".as_slice(),
            b"DM file.rs\0".as_slice(),
            b"DT file.rs\0".as_slice(),
            b"DR file.rs\0orig.rs\0".as_slice(),
            b"DC file.rs\0orig.rs\0".as_slice(),
            b"M? file.rs\0".as_slice(),
            b"?! file.rs\0".as_slice(),
        ] {
            assert!(
                parse_git_porcelain_z(bad).is_err(),
                "Invalid porcelain record {:?} MUST fail closed!",
                String::from_utf8_lossy(bad)
            );
        }

        // H17-05: Two sibling subdirectories of one Git checkout share the exact same canonical_repo_key!
        let base = std::env::temp_dir().join(format!("eq_c18_git_{}", uuid::Uuid::new_v4().simple()));
        let sub_a = base.join("web");
        let sub_b = base.join("src").join("nested");
        std::fs::create_dir_all(&sub_a).unwrap();
        std::fs::create_dir_all(&sub_b).unwrap();
        let init = Command::new("git").arg("-C").arg(&base).args(["init", "-q"]).output().unwrap();
        assert!(init.status.success());
        let k_root = canonical_repo_key(&base.to_string_lossy());
        let k_a = canonical_repo_key(&sub_a.to_string_lossy());
        let k_b = canonical_repo_key(&sub_b.to_string_lossy());
        assert_eq!(k_root, k_a);
        assert_eq!(k_root, k_b);

        // L23-02: Case-sensitive checkout keys preserve exact case (`/projects/Example` != `/projects/example`),
        // while case-insensitive keys fold ASCII case consistently.
        assert_ne!(
            canonical_repo_key_with_case("/projects/Example", false),
            canonical_repo_key_with_case("/projects/example", false),
            "Case-sensitive checkout keys MUST NOT collide across case-differentiated roots!"
        );
        assert_eq!(
            canonical_repo_key_with_case("/projects/Example", true),
            canonical_repo_key_with_case("/projects/example", true),
            "Case-insensitive checkout keys must unify differing ASCII case"
        );

        // H18-03 + L18-02: Real 2-OS-process competing lock contention + thread Barrier contention
        // + concurrent `mutate_locked_at` revision preservation!
        let cfg_p = base.join("config.toml");
        let lock_p = cfg_p.with_extension("toml.lock");
        let init_cfg = EquinoxConfig::default();
        init_cfg.save_to(&cfg_p).unwrap();

        // 1) Real cross-process OS lock test (`LockFileEx` / `flock`) spawning a competing test process
        let ready_p = base.join("proc_ready.flag");
        let done_p = base.join("proc_done.flag");
        if let Ok(exe) = std::env::current_exe() {
            let mut child = Command::new(exe)
                .args([
                    "--exact",
                    "config::tests::cycle19_cross_process_file_lock_helper",
                    "--nocapture",
                ])
                .env("EQUINOX_TEST_LOCK_PATH", &lock_p)
                .env("EQUINOX_TEST_LOCK_READY", &ready_p)
                .env("EQUINOX_TEST_LOCK_DONE", &done_p)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn competing lock process");
            let wait_start = std::time::Instant::now();
            while !ready_p.exists() && wait_start.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(15));
            }
            assert!(ready_p.exists(), "Competing OS process must signal lock acquisition");
            with_file_lock(&lock_p, || {
                assert!(
                    done_p.exists(),
                    "Parent OS process MUST block until competing child process releases OS file lock!"
                );
                Ok(())
            })
            .unwrap();
            let st = child.wait().unwrap();
            assert!(st.success(), "Competing lock helper process must exit cleanly");
        }

        // 2) Same-process 2-thread Barrier lock test
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let first_released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let b2 = barrier.clone();
        let r2 = first_released.clone();
        let lp2 = lock_p.clone();
        let t1 = std::thread::spawn(move || {
            with_file_lock(&lp2, || {
                b2.wait();
                std::thread::sleep(Duration::from_millis(120));
                r2.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
        });
        barrier.wait();
        with_file_lock(&lock_p, || {
            assert!(
                first_released.load(std::sync::atomic::Ordering::SeqCst),
                "Second contender MUST block until first lock holder releases!"
            );
            Ok(())
        })
        .unwrap();
        t1.join().unwrap();

        // H18-03: Concurrent writer updating `user_profile` via `mutate_locked_at` preserves quota revision written on disk!
        let mut stale_writer = EquinoxConfig::load_from(&cfg_p).unwrap();
        let mut quota_writer = EquinoxConfig::load_from(&cfg_p).unwrap();
        EquinoxConfig::mutate_locked_at(&mut quota_writer, &cfg_p, |c| {
            c.weekly_quota.bump_provider_revision("claude");
            c.economics.claude_monthly_usd = 125.0;
            Ok(())
        })
        .unwrap();
        EquinoxConfig::mutate_locked_at(&mut stale_writer, &cfg_p, |c| {
            c.user_profile.focus_note = "Rust perf".into();
            Ok(())
        })
        .unwrap();
        let final_disk = EquinoxConfig::load_from(&cfg_p).unwrap();
        assert_eq!(final_disk.weekly_quota.provider_revision("claude"), 1);
        assert_eq!(usd_cents(final_disk.economics.claude_monthly_usd), 12500);
        assert_eq!(final_disk.user_profile.focus_note, "Rust perf");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cycle19_cross_process_file_lock_helper() {
        let Ok(lock_path) = std::env::var("EQUINOX_TEST_LOCK_PATH") else {
            return;
        };
        let ready_path = std::env::var("EQUINOX_TEST_LOCK_READY").unwrap();
        let done_path = std::env::var("EQUINOX_TEST_LOCK_DONE").unwrap();
        with_file_lock(Path::new(&lock_path), || {
            std::fs::write(&ready_path, "locked")?;
            std::thread::sleep(Duration::from_millis(180));
            std::fs::write(&done_path, "done")?;
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn cycle42_m41_03_04_admin_dir_redirect_and_git_bare_booleans() {
        let base = std::env::temp_dir().join(format!(
            "eq_c42_git_{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&base).unwrap();

        // 1) Positive control: genuine non-bare separate git dir
        let wt_ok = base.join("wt_ok");
        let sep_ok = base.join("sep_ok.git");
        std::fs::create_dir_all(&wt_ok).unwrap();
        std::fs::create_dir_all(sep_ok.join("objects")).unwrap();
        std::fs::write(sep_ok.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(sep_ok.join("config"), "[core] # inline\n\tbare = false ; ok\n").unwrap();
        std::fs::write(wt_ok.join(".git"), format!("gitdir: {}\n", sep_ok.display())).unwrap();
        assert!(
            validate_linked_gitdir_file(&wt_ok, &wt_ok.join(".git")),
            "Positive control: genuine non-bare separate-git-dir must pass"
        );

        // 2) M41-04 + M42-04 + L42-02: ALL valid Git bare boolean forms (including same-line
        //    `[core] bare = true`, UTF-8 BOM, hex `0x1`, unterminated `"false`, AND matching own
        //    `worktree = <wt>`!) MUST be rejected, while `bare = 0k` (false) passes!
        let wt_0k = base.join("wt_bare_0k");
        let gd_0k = base.join("gd_bare_0k.git");
        std::fs::create_dir_all(&wt_0k).unwrap();
        std::fs::create_dir_all(gd_0k.join("objects")).unwrap();
        std::fs::write(gd_0k.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(gd_0k.join("config"), "[core]\n\tbare = 0k\n").unwrap();
        std::fs::write(wt_0k.join(".git"), format!("gitdir: {}\n", gd_0k.display())).unwrap();
        assert!(
            validate_linked_gitdir_file(&wt_0k, &wt_0k.join(".git")),
            "M42-04: Git treats `bare = 0k` as false; non-bare separate git dir must pass"
        );

        let bare_cases: Vec<(&str, Box<dyn Fn(&Path) -> String>)> = vec![
            ("bare = on", Box::new(|_| "[core]\n\tbare = on\n".into())),
            ("valueless bare", Box::new(|_| "[core]\n\tbare\n".into())),
            ("bare = yes", Box::new(|_| "[core]\n\tbare = yes\n".into())),
            ("bare = 2", Box::new(|_| "[core]\n\tbare = 2\n".into())),
            ("bare = 0x1", Box::new(|_| "[core]\n\tbare = 0x1\n".into())),
            ("same-line core bare", Box::new(|_| "[core] bare = true\n".into())),
            ("UTF-8 BOM bare", Box::new(|_| "\u{FEFF}[core]\n\tbare = true\n".into())),
            ("unterminated quote", Box::new(|_| "[core]\n\tbare = \"false\n".into())),
            (
                "bare = true with OWN matching worktree",
                Box::new(|wt| {
                    format!(
                        "[core]\n\tbare = true\n\tworktree = {}\n",
                        wt.display().to_string().replace('\\', "/")
                    )
                }),
            ),
            (
                "valueless bare with OWN matching worktree",
                Box::new(|wt| {
                    format!(
                        "[core]\n\tbare\n\tworktree = {}\n",
                        wt.display().to_string().replace('\\', "/")
                    )
                }),
            ),
            ("invalid boolean fails closed", Box::new(|_| "[core]\n\tbare = maybe\n".into())),
        ];
        for (label, mk_cfg) in bare_cases {
            let slug = label.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
            let wt = base.join(format!("wt_{slug}"));
            let gd = base.join(format!("gd_{slug}.git"));
            std::fs::create_dir_all(&wt).unwrap();
            std::fs::create_dir_all(gd.join("objects")).unwrap();
            std::fs::write(gd.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::write(gd.join("config"), mk_cfg(&wt)).unwrap();
            std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gd.display())).unwrap();
            assert!(
                !validate_linked_gitdir_file(&wt, &wt.join(".git")),
                "M41-04 / M42-04: `{label}` MUST be rejected!"
            );
        }

        // 3) M41-04: Unreadable config (e.g. `config` is a directory -> non-NotFound I/O error) MUST fail closed!
        let wt_badcfg = base.join("wt_badcfg");
        let gd_badcfg = base.join("gd_badcfg.git");
        std::fs::create_dir_all(&wt_badcfg).unwrap();
        std::fs::create_dir_all(gd_badcfg.join("objects")).unwrap();
        std::fs::create_dir_all(gd_badcfg.join("config")).unwrap();
        std::fs::write(gd_badcfg.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(wt_badcfg.join(".git"), format!("gitdir: {}\n", gd_badcfg.display())).unwrap();
        assert!(
            !validate_linked_gitdir_file(&wt_badcfg, &wt_badcfg.join(".git")),
            "M41-04: Non-NotFound config read error MUST fail closed!"
        );

        // 4) M41-03 + M42-03: Regular `.git` pointer file targeting a junction/symlinked admin dir
        //    OR a linked admin dir with BOTH local `objects/` AND redirected `commondir` MUST be rejected!
        let wt_junc = base.join("wt_junc");
        let junc_admin = base.join("junc_admin.git");
        std::fs::create_dir_all(&wt_junc).unwrap();
        let created_redirect = {
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args([
                        "/C",
                        "mklink",
                        "/J",
                        &junc_admin.to_string_lossy(),
                        &sep_ok.to_string_lossy(),
                    ])
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false)
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&sep_ok, &junc_admin).is_ok()
            }
        };
        assert!(created_redirect, "M41-03: Test fixture must create directory junction/symlink");
        std::fs::write(wt_junc.join(".git"), format!("gitdir: {}\n", junc_admin.display())).unwrap();
        assert!(
            !validate_linked_gitdir_file(&wt_junc, &wt_junc.join(".git")),
            "M41-03: `.git` pointer targeting a symlink/junction admin directory MUST be rejected!"
        );

        // M42-03: Local `objects/` MUST NOT short-circuit a redirected `commondir`!
        let wt_obj_cd = base.join("wt_obj_commondir");
        let gd_obj_cd = base.join("gd_obj_commondir");
        std::fs::create_dir_all(&wt_obj_cd).unwrap();
        std::fs::create_dir_all(gd_obj_cd.join("objects")).unwrap();
        std::fs::write(gd_obj_cd.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(gd_obj_cd.join("commondir"), format!("{}\n", junc_admin.display())).unwrap();
        std::fs::write(gd_obj_cd.join("gitdir"), format!("{}\n", wt_obj_cd.join(".git").display())).unwrap();
        std::fs::write(wt_obj_cd.join(".git"), format!("gitdir: {}\n", gd_obj_cd.display())).unwrap();
        assert!(
            !validate_linked_gitdir_file(&wt_obj_cd, &wt_obj_cd.join(".git")),
            "M42-03: Local `objects/` MUST NOT bypass redirected `commondir` validation!"
        );

        // M42-04 + M43-01 + M43-02:
        // 1) Invalid unquoted escapes (`fal\se`, `\0`) and quoted whitespace (`" false "`) MUST fail closed!
        // 2) Linked worktree attached to bare common repo (real `git -C bare.git worktree add`) is ACCEPTED!
        // 3) Linked worktree with corrupt `$GIT_COMMON_DIR/config` is REJECTED!
        // 4) Linked worktree with `extensions.worktreeConfig = true` + `config.worktree` `bare = true` is REJECTED!
        for (label, cfg_body) in [
            ("unquoted_bad_escape", "[core]\n\tbare = fal\\se\n"),
            ("unquoted_zero_escape", "[core]\n\tbare = \\0\n"),
            ("quoted_ws_false", "[core]\n\tbare = \" false \"\n"),
            ("overflow_int_g", "[core]\n\tbare = 9999999999999999g\n"),
            ("m44_2g_over_i32", "[core]\n\tbare = 2g\n"),
            ("m44_neg2g_over_i32", "[core]\n\tbare = -2g\n"),
            ("m44_over_i32", "[core]\n\tbare = 2147483648\n"),
            ("m44_min_i32", "[core]\n\tbare = -2147483648\n"),
            ("m44_invalid_octal_08", "[core]\n\tbare = 08\n"),
            ("m44_trailing_space_0", "[core]\n\tbare = \"0 \"\n"),
            ("m44_nbsp_after_false", "[core]\n\tbare = false\u{00A0}\n"),
            ("m44_bare_true_no_eq", "[core]\n\tbare true\n"),
            ("m44_bad_escape_other_sec", "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = bad\\q\n"),
            ("m45_subsection_override", "[core]\n\tbare = true\n[core \"x\"]\n\tbare = false\n"),
            ("m45_cont_section_name", "[co\\\nre]\n\tbare = false\n"),
            ("m45_cont_var_name", "[core]\n\tba\\\nre = false\n"),
            ("m45_cont_subsection", "[core \"a\\\nb\"]\n\tbare = false\n"),
            ("m45_leading_space_sec", "[ core \"x\"]\n\tbare = false\n"),
            ("m46_valueless_hash_comment", "[core]\n\tbare = false\n[alias]\n\tx #comment\n"),
            ("m46_valueless_semi_comment", "[core]\n\tbare = false\n[alias]\n\tx;comment\n"),
            ("m46_valueless_worktree_comment", "[core]\n\tworktree # comment\n"),
            ("l46_quoted_eof_backslash", "[core]\n\tbare = \"false\\"),
            ("m47_space_bs_eof", "[core]\n\tbare = false \\"),
            ("m47_tab_bs_eof", "[core]\n\tbare = false\t\\"),
            ("m47_space_bs_nl", "[core]\n\tbare = false \\\n"),
            ("m47_tab_bs_nl", "[core]\n\tbare = false\t\\\n"),
            ("m47_space_bs_nl_comment", "[core]\n\tbare = false \\\n# comment\n"),
        ] {
            let wt = base.join(format!("wt_m43_{label}"));
            let gd = base.join(format!("gd_m43_{label}.git"));
            std::fs::create_dir_all(&wt).unwrap();
            std::fs::create_dir_all(gd.join("objects")).unwrap();
            std::fs::write(gd.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::write(gd.join("config"), cfg_body).unwrap();
            std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gd.display())).unwrap();
            assert!(
                !validate_linked_gitdir_file(&wt, &wt.join(".git")),
                "M43-01 / M44-01 / M44-02: Malformed Git config `{label}` MUST be rejected!"
            );
        }

        // M44-01 + M44-02 positive Git 2.49 boundary parity:
        // `" 0"` (false), `00` (octal false), `1g` / `07` / `2147483647` (true), AND valid multiline `\` continuation!
        assert_eq!(parse_git_config_bool(" 0"), Ok(false));
        assert_eq!(parse_git_config_bool("00"), Ok(false));
        assert_eq!(parse_git_config_bool("07"), Ok(true));
        assert_eq!(parse_git_config_bool("1g"), Ok(true));
        assert_eq!(parse_git_config_bool("2147483647"), Ok(true));
        assert_eq!(parse_git_config_bool("-2147483647"), Ok(true));
        let wt_cont = base.join("wt_m44_multiline");
        let gd_cont = base.join("gd_m44_multiline.git");
        std::fs::create_dir_all(&wt_cont).unwrap();
        std::fs::create_dir_all(gd_cont.join("objects")).unwrap();
        std::fs::write(gd_cont.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            gd_cont.join("config"),
            "[core]\n\tbare = fa\\\nlse\n[alias]\n\tco = checkout \\\n\t--quiet\n",
        )
        .unwrap();
        std::fs::write(wt_cont.join(".git"), format!("gitdir: {}\n", gd_cont.display())).unwrap();
        assert!(
            validate_linked_gitdir_file(&wt_cont, &wt_cont.join(".git")),
            "M44-01 / M44-02 / M45-02: Valid Git config with value-level `\\` continuation MUST be accepted!"
        );
        // L46-02 + M47-02: Unquoted trailing `\` at EOF without preceding space (`bare = false\`)
        // AND leading spaces before continuation (`bare =  \\\nfalse\n`) MUST be accepted (Git 2.49)!
        std::fs::write(gd_cont.join("config"), "[core]\nbare = false\\").unwrap();
        assert!(
            validate_linked_gitdir_file(&wt_cont, &wt_cont.join(".git")),
            "L46-02: Unquoted trailing backslash at EOF (`bare = false\\`) MUST be accepted!"
        );
        std::fs::write(gd_cont.join("config"), "[core]\nbare =  \\\n  false\n").unwrap();
        assert!(
            validate_linked_gitdir_file(&wt_cont, &wt_cont.join(".git")),
            "M47-02: Leading spaces before continuation (`bare =  \\\\\\n  false`) MUST be accepted!"
        );

        // M47-03: Main worktree (`.git/` dir) with `extensions.worktreeConfig = true` MUST enforce
        // `config.worktree` overrides (`bare = true` AND conflicting `core.worktree`)!
        let main_wt = base.join("main_wt_ext");
        let other_wt = base.join("other_wt_ext");
        let main_dotgit = main_wt.join(".git");
        std::fs::create_dir_all(main_dotgit.join("objects")).unwrap();
        std::fs::create_dir_all(&other_wt).unwrap();
        std::fs::write(main_dotgit.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            main_dotgit.join("config"),
            "[core]\n\trepositoryformatversion = 1\n\tbare = false\n[extensions]\n\tworktreeConfig = true\n",
        )
        .unwrap();
        std::fs::write(main_dotgit.join("config.worktree"), "[core]\n\tbare = true\n").unwrap();
        assert!(
            !validate_git_dir_entry(&main_wt, &main_dotgit),
            "M47-03: Main worktree with `extensions.worktreeConfig=true` and `config.worktree` `bare=true` MUST be rejected!"
        );
        std::fs::write(
            main_dotgit.join("config.worktree"),
            format!("[core]\n\tworktree = {}\n", other_wt.to_string_lossy().replace('\\', "/")),
        )
        .unwrap();
        assert!(
            !validate_git_dir_entry(&main_wt, &main_dotgit),
            "M47-03: Main worktree with conflicting `core.worktree` in `config.worktree` MUST be rejected!"
        );
        // When `extensions.worktreeConfig = false`, `config.worktree` is ignored (matches Git 2.49)!
        std::fs::write(
            main_dotgit.join("config"),
            "[core]\n\trepositoryformatversion = 1\n\tbare = false\n[extensions]\n\tworktreeConfig = false\n",
        )
        .unwrap();
        std::fs::write(main_dotgit.join("config.worktree"), "[core]\n\tbare = true\n").unwrap();
        assert!(
            validate_git_dir_entry(&main_wt, &main_dotgit),
            "M47-03: When `extensions.worktreeConfig = false`, main worktree ignores `config.worktree`!"
        );

        // M43-02a: Linked worktree attached to a bare common repo -> ACCEPTED (matches Git 2.49!)
        let bare_common = base.join("common_bare.git");
        let wt_from_bare = base.join("wt_from_bare");
        let gd_from_bare = bare_common.join("worktrees").join("wt_from_bare");
        std::fs::create_dir_all(bare_common.join("objects")).unwrap();
        std::fs::create_dir_all(&wt_from_bare).unwrap();
        std::fs::create_dir_all(&gd_from_bare).unwrap();
        std::fs::write(bare_common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(bare_common.join("config"), "[core]\n\tbare = true\n").unwrap();
        std::fs::write(gd_from_bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(gd_from_bare.join("commondir"), "../..\n").unwrap();
        std::fs::write(gd_from_bare.join("gitdir"), format!("{}\n", wt_from_bare.join(".git").display())).unwrap();
        std::fs::write(wt_from_bare.join(".git"), format!("gitdir: {}\n", gd_from_bare.display())).unwrap();
        assert!(
            validate_linked_gitdir_file(&wt_from_bare, &wt_from_bare.join(".git")),
            "M43-02: Genuine linked worktree attached to a bare common repo MUST be accepted!"
        );

        // M43-02b: Linked worktree with `extensions.worktreeConfig = true` + `config.worktree` `bare = true` -> REJECTED!
        std::fs::write(
            bare_common.join("config"),
            "[core]\n\trepositoryformatversion = 1\n\tbare = false\n[extensions]\n\tworktreeConfig = true\n",
        )
        .unwrap();
        std::fs::write(gd_from_bare.join("config.worktree"), "[core]\n\tbare = true\n").unwrap();
        assert!(
            !validate_linked_gitdir_file(&wt_from_bare, &wt_from_bare.join(".git")),
            "M43-02: Linked worktree with `extensions.worktreeConfig=true` and `config.worktree` `bare=true` MUST be rejected!"
        );

        // M43-02c: Linked worktree with corrupt `$GIT_COMMON_DIR/config` -> REJECTED!
        let _ = std::fs::remove_file(gd_from_bare.join("config.worktree"));
        std::fs::write(bare_common.join("config"), "[core]\n\tbare = \"unterminated\n").unwrap();
        assert!(
            !validate_linked_gitdir_file(&wt_from_bare, &wt_from_bare.join(".git")),
            "M43-02: Linked worktree with corrupt `$GIT_COMMON_DIR/config` MUST fail closed!"
        );

        // M42-04: Linked worktree back-pointer branch MUST also reject `bare = true` in admin config!
        let wt_linked_bare = base.join("wt_linked_bare");
        let gd_linked_bare = base.join("gd_linked_bare");
        std::fs::create_dir_all(&wt_linked_bare).unwrap();
        std::fs::create_dir_all(&gd_linked_bare).unwrap();
        std::fs::write(gd_linked_bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(gd_linked_bare.join("commondir"), format!("{}\n", sep_ok.display())).unwrap();
        std::fs::write(gd_linked_bare.join("gitdir"), format!("{}\n", wt_linked_bare.join(".git").display())).unwrap();
        std::fs::write(gd_linked_bare.join("config"), "[core] bare = true\n").unwrap();
        std::fs::write(wt_linked_bare.join(".git"), format!("gitdir: {}\n", gd_linked_bare.display())).unwrap();
        assert!(
            !validate_linked_gitdir_file(&wt_linked_bare, &wt_linked_bare.join(".git")),
            "M42-04: Linked worktree admin dir with `[core] bare = true` MUST be rejected!"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn magnitude_p0_p1_p2_normalization_dual_lane_placement_and_cli_parser() {
        // P0: Endpoint normalization for Ollama and Magnitude (:10100 -> /inference/v1)
        assert_eq!(
            EquinoxConfig::normalize_local_endpoint("http://127.0.0.1:10100", "external"),
            "http://127.0.0.1:10100/inference/v1"
        );
        assert_eq!(
            EquinoxConfig::normalize_local_endpoint("http://localhost:10100/", "auto"),
            "http://localhost:10100/inference/v1"
        );
        assert_eq!(
            EquinoxConfig::normalize_local_endpoint("http://[::1]:10100/inference", "external"),
            "http://[::1]:10100/inference/v1"
        );
        assert_eq!(
            EquinoxConfig::normalize_local_endpoint("http://127.0.0.1:10100/inference/v1", "external"),
            "http://127.0.0.1:10100/inference/v1"
        );
        assert!(LocalEngineConfig::is_magnitude_endpoint("http://127.0.0.1:10100/inference/v1"));
        assert!(LocalEngineConfig::is_magnitude_endpoint("http://localhost:10100"));
        assert!(!LocalEngineConfig::is_magnitude_endpoint("http://127.0.0.1:11434/v1"));
        assert!(!LocalEngineConfig::is_magnitude_endpoint("http://127.0.0.1:101000/v1"));

        // P1: Dual-Lane `for_coder_role` + unified `coder_model_name`
        let mut cfg = EquinoxConfig::default();
        cfg.local_engine.mode = "auto".into();
        cfg.local_engine.endpoint = "http://127.0.0.1:11434/v1".into();
        cfg.local_engine.model = "granite4:tiny-h".into();
        cfg.local_engine.coder_model = Some("qwen3-coder-30b-a3b".into());
        cfg.local_engine.coder_backend = Some("magnitude".into());
        assert_eq!(cfg.local_engine.coder_model_name(), "qwen3-coder-30b-a3b");
        assert!(cfg.local_engine.is_dual_lane_active());
        let coder = cfg.local_engine.for_coder_role();
        assert_eq!(coder.model, "qwen3-coder-30b-a3b");
        assert_eq!(coder.endpoint, "http://127.0.0.1:10100/inference/v1");
        assert_eq!(coder.mode, "external");

        // P2: Placement & RAM spill guard MUST NOT drop to 0 MiB on external Magnitude MoE!
        assert_eq!(cfg.estimated_model_placement(Some(16_384)), ModelPlacement::VramRam);
        assert!(
            cfg.estimated_ram_spill_mb(Some(16_384)) >= 4096,
            "30B MoE on 16GB VRAM MUST report realistic RAM spill!"
        );
        cfg.local_engine.coder_model = Some("qwen3-next-80b-a3b".into());
        assert_eq!(cfg.estimated_model_placement(Some(16_384)), ModelPlacement::VramRamNvme);
        // Unrecognized Magnitude model MUST stay conservative (Unknown + 6 GiB spill floor)!
        cfg.local_engine.coder_model = Some("mystery-frontier-moe".into());
        assert_eq!(cfg.estimated_model_placement(Some(16_384)), ModelPlacement::Unknown);
        assert_eq!(cfg.estimated_ram_spill_mb(Some(16_384)), 6144);
        assert!(cfg.effective_min_free_ram_mb(Some(16_384)) >= 8192);

        // Compact 8B model on 16 GB VRAM -> VramOnly & 0 spill!
        cfg.local_engine.coder_model = Some("rnj-1:latest".into());
        cfg.local_engine.coder_backend = Some("ollama".into());
        cfg.local_engine.coder_endpoint = Some("http://127.0.0.1:11434/v1".into());
        assert_eq!(cfg.estimated_model_placement(Some(16_384)), ModelPlacement::VramOnly);
        assert_eq!(cfg.estimated_ram_spill_mb(Some(16_384)), 0);

        // P2: Pure parser for `magnitude hardware --json` + `magnitude memory show --json`
        let hw_j = serde_json::json!({
            "gpu": { "name": "NVIDIA RTX 4070 Ti SUPER", "vram_gb": 16.0 },
            "ram_total_gb": 64.0,
            "storage": { "read_mb_s": 6850.0 }
        });
        let mem_j = serde_json::json!({
            "ram_budget_gb": 32.0
        });
        let snap = parse_magnitude_cli_json(Some(&hw_j), Some(&mem_j)).unwrap();
        assert!(snap.detected);
        assert_eq!(snap.gpu_name.as_deref(), Some("NVIDIA RTX 4070 Ti SUPER"));
        assert_eq!(snap.vram_total_mb, Some(16_384));
        assert_eq!(snap.ram_budget_mb, Some(32_768));
        assert_eq!(snap.nvme_read_mb_s, Some(6850));
        assert!(snap.tier_summary.contains("NVMe 6850 MB/s"));

        // H-01 + M-06: Strict URL validation, HTTPS & 127.0.0.2 normalization, cross-origin credential isolation & redaction
        assert_eq!(
            EquinoxConfig::normalize_local_endpoint("https://localhost:10100", "external"),
            "https://localhost:10100/inference/v1"
        );
        assert_eq!(
            EquinoxConfig::normalize_local_endpoint("http://127.0.0.2:10100/inference", "external"),
            "http://127.0.0.2:10100/inference/v1"
        );
        assert!(LocalEngineConfig::parse_and_validate_endpoint("https://evil.example/v1", "external", true).is_err());
        assert!(LocalEngineConfig::parse_and_validate_endpoint("http://user:pass@127.0.0.1:10100/inference/v1", "external", true).is_err());
        assert!(LocalEngineConfig::parse_and_validate_endpoint("http://127.0.0.1:10100/inference/v1?x=1", "external", true).is_err());
        assert!(LocalEngineConfig::parse_and_validate_endpoint("http://127.0.0.1:10100/inference/v1#frag", "external", true).is_err());
        assert!(!LocalEngineConfig::is_magnitude_endpoint("http://127.0.0.1:8080/foo/inference/v1/bar"));
        assert!(!LocalEngineConfig::is_ollama_endpoint("http://127.0.0.1:9999/path/:11434"));

        let mut cred_cfg = EquinoxConfig::default().local_engine;
        cred_cfg.endpoint = "http://127.0.0.1:11434/v1".into();
        cred_cfg.api_key = Some("sk-primary-secret".into());
        cred_cfg.coder_backend = Some("magnitude".into());
        cred_cfg.coder_model = Some("qwen3-coder-30b-a3b".into());
        let coder_cross_origin = cred_cfg.for_coder_role();
        assert_eq!(coder_cross_origin.api_key, None, "H-01: Primary api_key MUST NOT leak to distinct coder origin!");
        cred_cfg.coder_api_key = Some("sk-coder-only".into());
        assert_eq!(cred_cfg.for_coder_role().api_key.as_deref(), Some("sk-coder-only"));
        let redacted = cred_cfg.redacted_for_api();
        let red_json = serde_json::to_value(&redacted).unwrap();
        assert!(
            red_json.get("api_key").is_none() && red_json.get("coder_api_key").is_none(),
            "L-01 + H-01: PublicLocalEngineConfig DTO MUST structurally omit api_key & coder_api_key! json={red_json}"
        );
        assert!(
            red_json.get("coder_model").is_some()
                && red_json.get("coder_endpoint").is_some()
                && red_json.get("coder_backend").is_some(),
            "L-01: PublicLocalEngineConfig DTO MUST serialize all Dual-Lane coder fields! json={red_json}"
        );

        // H-05 (Cycle 4): Catalog-aware footprint MUST estimate `qwen4:latest` (~34.4 GB) & conservative unknown models!
        let mut q4_cfg = EquinoxConfig::default();
        q4_cfg.local_engine.endpoint = "http://127.0.0.1:11434/v1".into();
        q4_cfg.local_engine.model = "qwen4:latest".into();
        assert!(
            q4_cfg.estimated_ram_spill_mb(Some(16_384)) >= 18_000,
            "H-05: qwen4:latest (34.4 GB) MUST produce heavy RAM spill on 16 GiB GPU! got={}",
            q4_cfg.estimated_ram_spill_mb(Some(16_384))
        );
        assert!(
            q4_cfg.effective_min_free_ram_mb(Some(16_384)) >= 20_000,
            "H-05: qwen4:latest cold load MUST NOT pass with 8 GiB free RAM!"
        );
        let mut unk_cfg = EquinoxConfig::default();
        unk_cfg.local_engine.endpoint = "http://127.0.0.1:11434/v1".into();
        unk_cfg.local_engine.model = "mystery-custom-checkpoint:latest".into();
        assert!(
            unk_cfg.estimated_ram_spill_mb(Some(16_384)) > 0,
            "H-05: Unrecognized non-catalog model MUST get conservative positive spill on 16 GiB GPU!"
        );
        // H-05 (Cycle 5): Explicitly tagged larger variant (`deepseek-r1:70b`) MUST NOT inherit `deepseek-r1:14b`!
        let mut ds70 = EquinoxConfig::default();
        ds70.local_engine.endpoint = "http://127.0.0.1:11434/v1".into();
        ds70.local_engine.model = "deepseek-r1:70b".into();
        assert!(
            ds70.estimated_ram_spill_mb(Some(16_384)) >= 25_000,
            "H-05: deepseek-r1:70b MUST estimate ~44 GB (heavy spill on 16 GiB GPU), NOT deepseek-r1:14b! got={}",
            ds70.estimated_ram_spill_mb(Some(16_384))
        );

        // H-01 (Cycle 5): Model-only coder inheriting primary origin MUST lose `coder_api_key` when primary origin changes!
        let mut inh_cred = EquinoxConfig::default().local_engine;
        inh_cred.endpoint = "https://origin-a.example/v1".into();
        inh_cred.mode = "external".into();
        inh_cred.coder_model = Some("coder-m".into());
        inh_cred.coder_endpoint = None;
        inh_cred.coder_backend = None;
        inh_cred.coder_api_key = Some("sk-coder-origin-a".into());
        inh_cred.set_primary_endpoint("https://origin-b.example/v1".into(), Some("external"));
        assert_eq!(
            inh_cred.coder_api_key, None,
            "H-01: Inherited coder_api_key MUST be cleared when primary origin changes!"
        );
        assert_eq!(inh_cred.for_coder_role().api_key, None);

        // H-07 (Cycle 5): Non-loopback plaintext HTTP endpoint MUST be rejected even when `require_loopback = false`!
        assert!(
            LocalEngineConfig::parse_and_validate_endpoint("http://remote.example.com/v1", "external", false).is_err(),
            "H-07: Remote non-loopback endpoint MUST require https://!"
        );
        assert!(
            LocalEngineConfig::parse_and_validate_endpoint("https://remote.example.com/v1", "external", false).is_ok()
        );
        // llama-server backend default route (`M-06`)
        cred_cfg.coder_endpoint = None;
        cred_cfg.coder_backend = Some("llama-server".into());
        assert_eq!(cred_cfg.for_coder_role().endpoint, "http://127.0.0.1:8080/v1");

        // M-03: 30B Magnitude on 24 GiB GPU MUST NOT classify as VramOnly (keeps safe RAM floor),
        // and unknown non-Magnitude models MUST return Unknown (not VramOnly)!
        let mut cfg24 = EquinoxConfig::default();
        cfg24.local_engine.endpoint = "http://127.0.0.1:10100/inference/v1".into();
        cfg24.local_engine.model = "qwen3-coder-30b-a3b".into();
        cfg24.local_engine.mode = "external".into();
        assert_eq!(cfg24.estimated_model_placement(Some(24_576)), ModelPlacement::VramRam);
        assert!(cfg24.estimated_ram_spill_mb(Some(24_576)) >= 2048);
        cfg24.local_engine.endpoint = "http://127.0.0.1:11434/v1".into();
        cfg24.local_engine.model = "mystery-unlabeled-model".into();
        assert_eq!(cfg24.estimated_model_placement(Some(24_576)), ModelPlacement::Unknown);

        // L-02: Empty `{}` or unrelated JSON MUST NOT report detected=true!
        assert!(parse_magnitude_cli_json(Some(&serde_json::json!({})), None).is_none());
        assert!(parse_magnitude_cli_json(Some(&serde_json::json!({"ok": true})), Some(&serde_json::json!({}))).is_none());
        // Partial memory-only response (hardware failed) MUST still parse cleanly!
        let mem_only = parse_magnitude_cli_json(None, Some(&serde_json::json!({"ram_budget_gb": 24.0}))).unwrap();
        assert_eq!(mem_only.ram_budget_mb, Some(24_576));

        // Magnitude v0.3.40 nested real CLI JSON schema (`hardware.accelerators`, `memoryDomains`, `pools`)
        let v0340_hw = serde_json::json!({
            "hardware": {
                "accelerators": [
                    { "name": "AMD Radeon(TM) Graphics", "executors": [{"backend": "vulkan"}] },
                    { "name": "NVIDIA GeForce RTX 4080 SUPER", "executors": [{"backend": "cuda"}, {"backend": "vulkan"}] }
                ],
                "totalSystemMemoryBytes": 33963393024u64,
                "memoryDomains": [
                    { "kind": "System", "totalBytes": 33963393024u64, "availableBytes": 21746940032u64 },
                    { "kind": "PhysicalDevice", "totalBytes": 16824401920u64 }
                ]
            }
        });
        let v0340_mem = serde_json::json!({
            "mode": "automatic",
            "pools": [
                { "pool": "System memory", "kind": "System", "physicalBytes": 33963393024u64, "effectiveBytes": 33963393024u64 },
                { "pool": "NVIDIA GeForce RTX 4080 SUPER · GPU 1", "kind": "PhysicalDevice", "physicalBytes": 16824401920u64, "effectiveBytes": 16824401920u64 }
            ]
        });
        let real_snap = parse_magnitude_cli_json(Some(&v0340_hw), Some(&v0340_mem)).unwrap();
        assert_eq!(real_snap.gpu_name.as_deref(), Some("NVIDIA GeForce RTX 4080 SUPER"));
        assert_eq!(real_snap.vram_total_mb, Some(16045));
        assert_eq!(real_snap.ram_total_mb, Some(32390));
        assert!(real_snap.tier_summary.contains("VRAM") && real_snap.tier_summary.contains("RAM"));
    }

    #[test]
    fn readonly_cli_json_drains_large_pipe_and_enforces_cap() {
        // M-01 + C2-M01 + C2-L02: Mandatory assertions (NO `if let Some` silent skip!) verifying:
        // 1) >80 KiB JSON stdout drains without pipe-buffer deadlock
        // 2) >300 KiB stdout is rejected cleanly
        // 3) Contradictory port/path backend classification (`C2-M04`) and `set_primary_endpoint` key clearing (`C2-H01`)
        // 4) Collision-free `canonical_repo_scope` (`C2-H02`)
        #[cfg(windows)]
        let (bin, ok_args, big_args, hang_args): (&str, Vec<&str>, Vec<&str>, Vec<&str>) = (
            "powershell",
            vec!["-NoProfile", "-Command", "$p = 'x' * 90000; [Console]::Out.Write('{\"pad\":\"' + $p + '\"}')"],
            vec!["-NoProfile", "-Command", "$p = 'x' * 310000; [Console]::Out.Write('{\"pad\":\"' + $p + '\"}')"],
            vec!["-NoProfile", "-Command", "Start-Sleep -Seconds 10; [Console]::Out.Write('{\"ok\":true}')"],
        );
        #[cfg(not(windows))]
        let (bin, ok_args, big_args, hang_args): (&str, Vec<&str>, Vec<&str>, Vec<&str>) = (
            "sh",
            vec!["-c", "printf '{\"pad\":\"%090000d\"}' 0"],
            vec!["-c", "printf '{\"pad\":\"%0310000d\"}' 0"],
            vec!["-c", "sleep 10; printf '{\"ok\":true}'"],
        );
        let val = run_readonly_cli_json_bounded(bin, &ok_args, 8000)
            .expect("C2-L02: >80 KiB JSON drain MUST succeed (mandatory assertion)!");
        assert_eq!(val["pad"].as_str().map(str::len), Some(90_000));
        assert!(
            run_readonly_cli_json_bounded(bin, &big_args, 8000).is_none(),
            "M-01: CLI output exceeding 256 KiB cap MUST be rejected!"
        );
        let t0 = std::time::Instant::now();
        assert!(
            run_readonly_cli_json_bounded(bin, &hang_args, 350).is_none(),
            "C2-M01: Timed-out subprocess MUST return None!"
        );
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(4),
            "C2-M01: Timed-out subprocess MUST return promptly without hanging!"
        );

        // C2-M04: Ollama port with `/inference/v1` path MUST NOT classify as BOTH Ollama and Magnitude!
        let dual_ep = "http://127.0.0.1:11434/inference/v1";
        assert!(LocalEngineConfig::is_ollama_endpoint(dual_ep));
        assert!(!LocalEngineConfig::is_magnitude_endpoint(dual_ep));
        assert_eq!(LocalEngineConfig::backend_kind_for_endpoint(dual_ep, "managed_llama_server"), "ollama");
        assert_eq!(
            LocalEngineConfig::backend_kind_for_endpoint("http://127.0.0.1:1234/v1", "managed_llama_server"),
            "lm-studio"
        );

        // C2-H01: `set_primary_endpoint` clears `api_key` when origin changes, keeps when origin matches!
        let mut le = EquinoxConfig::default().local_engine;
        le.endpoint = "https://remote.example/v1".into();
        le.api_key = Some("sk-remote".into());
        le.set_primary_endpoint("http://127.0.0.1:11434/v1".into(), Some("auto"));
        assert_eq!(le.api_key, None, "C2-H01: Changing primary origin MUST clear primary api_key!");

        // C2-H02: Same-basename repos MUST produce distinct canonical memory scopes!
        let s_a = canonical_repo_scope("D:/CompanyA/Equinox");
        let s_b = canonical_repo_scope("D:/CompanyB/Equinox");
        assert_ne!(s_a, s_b, "C2-H02: Same-basename repos MUST NOT share a memory scope!");
        assert!(s_a.starts_with("repo:") && s_b.starts_with("repo:"));

        // H-07 + N-M03 (Cycle 7): Serialize a COMPLETE `EquinoxConfig::default()`, verify the clean
        // baseline loads `Ok`, then change ONLY the endpoint under test and assert the endpoint-specific
        // `https://` validation error from `validate_persisted_endpoints()` (NOT a TOML parse error)!
        assert_eq!(
            EquinoxConfig::normalize_local_endpoint("http://198.51.100.10:8080/v1", "external"),
            "",
            "H-07: normalize_local_endpoint MUST fail closed on plaintext non-loopback HTTP!"
        );
        let tmp_bad_toml = std::env::temp_dir().join(format!(
            "equinox_h07_full_endpoint_{}.toml",
            uuid::Uuid::new_v4()
        ));
        let valid_baseline = EquinoxConfig::default();
        valid_baseline.save_to(&tmp_bad_toml).unwrap();
        assert!(
            EquinoxConfig::load_from(&tmp_bad_toml).is_ok(),
            "N-M03: Valid serialized EquinoxConfig baseline MUST load cleanly!"
        );
        let mut bad_primary = EquinoxConfig::default();
        bad_primary.local_engine.mode = "external".into();
        bad_primary.local_engine.endpoint = "http://198.51.100.10:8080/v1".into();
        bad_primary.save_to(&tmp_bad_toml).unwrap();
        let err_primary = format!("{:#}", EquinoxConfig::load_from(&tmp_bad_toml).unwrap_err());
        assert!(
            err_primary.contains("https://") && err_primary.contains("local_engine.endpoint"),
            "N-M03: Expected validate_persisted_endpoints() https:// rejection for primary, got: {err_primary}"
        );
        let mut bad_coder = EquinoxConfig::default();
        bad_coder.local_engine.coder_endpoint = Some("http://198.51.100.10:8080/v1".into());
        bad_coder.save_to(&tmp_bad_toml).unwrap();
        let err_coder = format!("{:#}", EquinoxConfig::load_from(&tmp_bad_toml).unwrap_err());
        assert!(
            err_coder.contains("https://") && err_coder.contains("coder_endpoint"),
            "N-M03: Expected validate_persisted_endpoints() https:// rejection for coder, got: {err_coder}"
        );
        let _ = std::fs::remove_file(&tmp_bad_toml);

        // M-04 (Cycle 7): `which_binary` and `resolve_llama_server_bin` MUST reject an existing
        // directory (never treating a directory as a launchable executable!), and 16 GiB VRAM
        // placement-aware RAM threshold for `qwen3.5:9b` stays 3 GiB!
        let mut dir_bin = EquinoxConfig::default().local_engine;
        dir_bin.llama_server_bin = Some(std::env::temp_dir().to_string_lossy().to_string());
        assert!(
            dir_bin.resolve_llama_server_bin().is_none(),
            "M-04: Existing directory MUST NOT pass as a launchable llama-server executable!"
        );
        let mut broken_bin = EquinoxConfig::default().local_engine;
        broken_bin.llama_server_bin = Some("Z:/nonexistent_equinox_dir/llama-server-missing.exe".into());
        assert!(
            broken_bin.resolve_llama_server_bin().is_none(),
            "M-04: Broken explicit llama_server_bin MUST NOT silently fall back to bundled binary!"
        );
        let mut q9 = EquinoxConfig::default();
        q9.local_engine.endpoint = "http://127.0.0.1:11434/v1".into();
        q9.local_engine.model = "qwen3.5:9b".into();
        assert_eq!(
            q9.effective_min_free_ram_mb(Some(16_384)),
            3072,
            "M-04: Online Ollama qwen3.5:9b on 16 GiB VRAM MUST use 3 GiB floor, NOT 0-VRAM ~9.7 GiB!"
        );

        // H-05 (Cycle 7): CPU-only managed load (`gpu_layers = 0`) MUST NOT subtract GPU VRAM,
        // AND unmeasured managed weights MUST keep a conservative non-zero spill floor!
        let mut cpu_only = EquinoxConfig::default();
        cpu_only.local_engine.mode = "managed_llama_server".into();
        cpu_only.local_engine.model = "qwen3.5:9b".into();
        cpu_only.local_engine.gpu_layers = 0;
        cpu_only.local_engine.model_path = Some("Z:/nonexistent/model.gguf".into());
        assert!(
            cpu_only.estimated_ram_spill_mb(Some(16_384)) >= 6000,
            "H-05: CPU-only gpu_layers=0 MUST NOT assume VRAM absorbs weights! got={}",
            cpu_only.estimated_ram_spill_mb(Some(16_384))
        );
        let mut unmeasured_auto = EquinoxConfig::default();
        unmeasured_auto.local_engine.mode = "managed_llama_server".into();
        unmeasured_auto.local_engine.model = "qwen3.5:9b".into();
        unmeasured_auto.local_engine.gpu_layers = -1;
        unmeasured_auto.local_engine.model_path = Some("Z:/nonexistent/model.gguf".into());
        assert!(
            unmeasured_auto.estimated_ram_spill_mb(Some(16_384)) >= 2048,
            "H-05: Unmeasured managed weights MUST keep conservative non-zero RAM floor! got={}",
            unmeasured_auto.estimated_ram_spill_mb(Some(16_384))
        );

        // H-08 (Cycle 7): Case-sensitive path identity distinguishes `/Team/v1` from `/team/v1`
        // while normalizing scheme/host case & default ports!
        assert!(!LocalEngineConfig::endpoints_equal(
            "https://gateway.example/Team/v1",
            "https://gateway.example/team/v1"
        ));
        assert!(LocalEngineConfig::endpoints_equal(
            "HTTPS://GATEWAY.EXAMPLE:443/Team/v1/",
            "https://gateway.example/Team/v1"
        ));
        let mut case_lane = EquinoxConfig::default().local_engine;
        case_lane.mode = "external".into();
        case_lane.endpoint = "https://gateway.example/Team/v1".into();
        case_lane.model = "shared-m".into();
        case_lane.coder_endpoint = Some("https://gateway.example/team/v1".into());
        case_lane.coder_model = Some("shared-m".into());
        assert!(
            case_lane.is_dual_lane_active(),
            "H-08: Distinct case-sensitive paths `/Team/v1` vs `/team/v1` MUST report Dual-Lane active!"
        );

        // M-06 (Cycle 6): `for_coder_role()` MUST recompute `primary_backend` so Ollama primary NEVER
        // leaks into LM Studio / Custom / Magnitude coder lanes!
        let mut ol_to_lm = EquinoxConfig::default().local_engine;
        ol_to_lm.set_primary_endpoint_with_backend(
            "http://127.0.0.1:11434/v1".into(),
            Some("auto"),
            Some("ollama"),
        );
        ol_to_lm.set_coder_endpoint(
            Some("http://127.0.0.1:1234/v1".into()),
            Some("lm-studio".into()),
        );
        let derived_lm = ol_to_lm.for_coder_role();
        assert_eq!(
            derived_lm.primary_backend.as_deref(),
            Some("lm-studio"),
            "M-06: Coder LM Studio MUST NOT inherit primary_backend = ollama!"
        );
        ol_to_lm.set_coder_endpoint(
            Some("https://vllm.example.com/v1".into()),
            Some("custom".into()),
        );
        assert_eq!(
            ol_to_lm.for_coder_role().primary_backend,
            None,
            "M-06: Coder custom MUST clear inherited primary_backend = ollama!"
        );

        // Cycle 8 H1 (residual H-08): Sibling case-sensitive gateway paths `/Team/v1` vs `/team/v1`
        // MUST NOT inherit, preserve, or share credentials!
        let mut h1 = EquinoxConfig::default().local_engine;
        h1.mode = "external".into();
        h1.endpoint = "https://gateway.example/Team/v1".into();
        h1.api_key = Some("primary-team-secret".into());
        h1.coder_endpoint = Some("https://gateway.example/team/v1".into());
        h1.coder_backend = Some("custom".into());
        h1.coder_api_key = None;
        let h1_coder = h1.for_coder_role();
        assert_eq!(
            h1_coder.api_key, None,
            "H1: Primary credential for `/Team/v1` MUST NOT leak into sibling `/team/v1` coder lane!"
        );
        // Changing primary path case MUST clear `api_key` and inherited `coder_api_key`!
        let mut h1_upd = EquinoxConfig::default().local_engine;
        h1_upd.mode = "external".into();
        h1_upd.endpoint = "https://gateway.example/Team/v1".into();
        h1_upd.api_key = Some("primary-secret".into());
        h1_upd.coder_api_key = Some("inherited-coder-secret".into());
        h1_upd.set_primary_endpoint("https://gateway.example/team/v1".into(), Some("external"));
        assert_eq!(h1_upd.api_key, None, "H1: Path change `/Team/v1` -> `/team/v1` MUST clear primary api_key!");
        assert_eq!(
            h1_upd.coder_api_key, None,
            "H1: Path change on inherited coder endpoint MUST clear coder_api_key!"
        );
        let mut h1_coder_upd = EquinoxConfig::default().local_engine;
        h1_coder_upd.mode = "external".into();
        h1_coder_upd.coder_endpoint = Some("https://gateway.example/Team/v1".into());
        h1_coder_upd.coder_backend = Some("custom".into());
        h1_coder_upd.coder_api_key = Some("coder-team-secret".into());
        h1_coder_upd.set_coder_endpoint(
            Some("https://gateway.example/team/v1".into()),
            Some("custom".into()),
        );
        assert_eq!(
            h1_coder_upd.coder_api_key, None,
            "H1: Coder path change `/Team/v1` -> `/team/v1` MUST clear coder_api_key!"
        );

        // Cycle 8 H5 + Cycle 9 F-H03 + M6: Single-strip endpoint->native-base AND idempotent native-base canonicalizer!
        assert_eq!(
            LocalEngineConfig::ollama_native_api_base_from_endpoint("http://127.0.0.1:18080/Team/v1").as_deref(),
            Some("http://127.0.0.1:18080/Team")
        );
        assert_eq!(
            LocalEngineConfig::ollama_native_api_base_from_endpoint("http://127.0.0.1:18080/team/v1/").as_deref(),
            Some("http://127.0.0.1:18080/team")
        );
        assert_eq!(
            LocalEngineConfig::ollama_native_api_base_from_endpoint("http://127.0.0.1:18080/v1").as_deref(),
            Some("http://127.0.0.1:18080")
        );
        // F-H03 exact counterexample: `/Team/api/v1` strips `/v1` ONCE -> `/Team/api`, and
        // `canonicalize_native_ollama_base` NEVER strips `/api` or `/v1` a second time!
        let nested_base = LocalEngineConfig::ollama_native_api_base_from_endpoint(
            "http://127.0.0.1:18080/Team/api/v1",
        )
        .unwrap();
        assert_eq!(nested_base, "http://127.0.0.1:18080/Team/api");
        assert_eq!(
            LocalEngineConfig::canonicalize_native_ollama_base(&nested_base).as_deref(),
            Some("http://127.0.0.1:18080/Team/api"),
            "F-H03: Re-canonicalizing a native base MUST NEVER strip `/api` into `/Team`!"
        );
        let double_v1 = LocalEngineConfig::ollama_native_api_base_from_endpoint(
            "http://127.0.0.1:18080/v1/v1",
        )
        .unwrap();
        assert_eq!(double_v1, "http://127.0.0.1:18080/v1");
        assert_eq!(
            LocalEngineConfig::canonicalize_native_ollama_base(&double_v1).as_deref(),
            Some("http://127.0.0.1:18080/v1"),
            "F-H03: Re-canonicalizing `/v1` native base MUST remain idempotent!"
        );

        // F-L03 shared endpoint classification & loopback parity fixture table (mirrored in web/test_magnitude_selectors.mjs!):
        assert!(!LocalEngineConfig::is_loopback_url(
            &LocalEngineConfig::parse_http_endpoint_url("https://127.example.test/v1").unwrap()
        ));
        assert!(LocalEngineConfig::is_loopback_url(
            &LocalEngineConfig::parse_http_endpoint_url("http://127.0.0.1:11434/v1").unwrap()
        ));
        assert_eq!(
            LocalEngineConfig::backend_kind_for_endpoint("http://127.0.0.1:18080/Team/inference/v1", "external"),
            "custom",
            "F-L03: Prefixed `/Team/inference/v1` on non-reserved port MUST classify as `custom`, NOT `magnitude`!"
        );
        assert_eq!(
            LocalEngineConfig::backend_kind_for_endpoint("http://127.0.0.1:18080/inference/v1", "external"),
            "magnitude"
        );
        // F-L03 + C10-L01 parity: empty `?` / `#`, whitespace & Unicode control chars MUST be rejected identically in Rust & TS!
        for bad_ep in [
            "http://127.0.0.1:11434/v1?",
            "http://127.0.0.1:11434/v1#",
            "http://localhost:11434/has space",
            "http://127.0.0.1:11434/a\u{0001}b",
            "http://127.0.0.1:11434/a\u{007F}b",
            "http://127.0.0.1:11434/a\u{0085}b",
            "http://localhost:11434/v1\u{0085}",
            "\u{0085}http://localhost:11434/v1",
        ] {
            assert!(
                LocalEngineConfig::parse_http_endpoint_url(bad_ep).is_err(),
                "F-L03/C10-L01: Malformed endpoint `{bad_ep:?}` MUST be rejected by Rust parser!"
            );
            assert_eq!(
                LocalEngineConfig::backend_kind_for_endpoint(bad_ep, "external"),
                "custom",
                "F-L03/C10-L01: Malformed endpoint `{bad_ep:?}` MUST classify as `custom`!"
            );
        }
        assert!(LocalEngineConfig::is_canonical_default_ipv4_ollama_endpoint("http://127.0.0.1:11434/v1"));
        assert!(
            !LocalEngineConfig::is_canonical_default_ipv4_ollama_endpoint("http://localhost:11434/v1"),
            "C10-H02: `localhost` MUST NOT match canonical literal IPv4 `127.0.0.1:11434`!"
        );
        assert!(!LocalEngineConfig::is_canonical_default_ipv4_ollama_endpoint("http://127.0.0.2:11434/v1"));
        assert!(!LocalEngineConfig::is_canonical_default_ipv4_ollama_endpoint("http://[::1]:11434/v1"));
        assert!(!LocalEngineConfig::is_canonical_default_ipv4_ollama_endpoint("http://127.0.0.1:11434/Team/v1"));
        assert!(!LocalEngineConfig::is_canonical_default_ipv4_ollama_endpoint("http://127.0.0.1:18080/v1"));

        // Cycle 8 M9: Partial GPU offload (`gpu_layers = 1`) on 16 GiB GPU with 6 GiB model MUST NOT
        // estimate 0 RAM spill — both with unknown metadata AND with parsed GGUF `block_count`!
        {
            let tmp_unknown = std::env::temp_dir().join(format!(
                "equinox_c8_m9_unknown_{}.gguf",
                uuid::Uuid::new_v4()
            ));
            let f = std::fs::File::create(&tmp_unknown).unwrap();
            f.set_len(10 * 1024 * 1024).unwrap(); // lightweight 10 MiB file for end-to-end spill check
            drop(f);
            // Exact 16 GiB GPU (`usable = 14848 MiB`) + 6 GiB (`6144 MiB`) model + `gpu_layers = 1` counterexample:
            let max_vram_unk = EquinoxConfig::managed_max_vram_weights_mb(
                1,
                16_384u64.saturating_sub(1536),
                6144,
                Some(&tmp_unknown.to_string_lossy()),
            );
            assert!(
                6144u64.saturating_sub(max_vram_unk) >= 5800,
                "M9: Unknown-metadata 6 GiB model at gpu_layers=1 on 16 GiB GPU MUST estimate heavy RAM spill! max_vram={max_vram_unk}"
            );
            // F-M08 exact counterexample: 12 GiB (12288 MiB) unknown-metadata GGUF at `gpu_layers = 64`
            // on 16 GiB GPU MUST NOT assume full offload (0 MiB spill); MUST keep >= 2579 MiB spill!
            let max_vram_64_unk = EquinoxConfig::managed_max_vram_weights_mb(
                64,
                16_384u64.saturating_sub(1536),
                12_288,
                Some(&tmp_unknown.to_string_lossy()),
            );
            let spill_64_unk = 12_288u64.saturating_sub(max_vram_64_unk);
            assert!(
                spill_64_unk >= 2579,
                "F-M08: Unknown-metadata 12 GiB model at gpu_layers=64 MUST NOT infer 0 spill! got={spill_64_unk}"
            );
            // Even high gpu_layers=999 with unknown metadata retains conservative spill floor (>0):
            let max_vram_999_unk = EquinoxConfig::managed_max_vram_weights_mb(
                999,
                16_384u64.saturating_sub(1536),
                12_288,
                Some(&tmp_unknown.to_string_lossy()),
            );
            assert!(
                12_288u64.saturating_sub(max_vram_999_unk) >= 6000,
                "F-M08 + N-M01: Unknown GGUF metadata MUST NEVER grant >50% offload credit!"
            );
            // N-M01 exact counterexample: 12,288 MiB GGUF with 160 blocks & `gpu_layers = 104`
            // (verified spill = 4,351 MiB, min RAM with 3,072 reserve > 5,000 MiB) — unknown metadata
            // MUST be AT LEAST as conservative (spill >= 4,351 MiB, rejecting 5,000 MiB available RAM)!
            let max_vram_104_unk = EquinoxConfig::managed_max_vram_weights_mb(
                104,
                16_384u64.saturating_sub(1536),
                12_288,
                Some(&tmp_unknown.to_string_lossy()),
            );
            let spill_104_unk = 12_288u64.saturating_sub(max_vram_104_unk);
            assert!(
                spill_104_unk >= 4351,
                "N-M01: Unknown-metadata 12 GiB model at gpu_layers=104 MUST stay >= verified 160-block spill (4351 MiB)! got={spill_104_unk}"
            );
            let eff_min_ram_104 = 3072u64.max(spill_104_unk.saturating_add(2048));
            assert!(
                eff_min_ram_104 > 5000,
                "N-M01: Unknown-metadata 12 GiB model at gpu_layers=104 MUST reject 5000 MiB available RAM! min={eff_min_ram_104}"
            );
            // C10-L03 exact boundary check: unknown metadata MUST require >= known 512-block (denom 513) RAM
            // at BOTH gpu_layers=104 AND gpu_layers=256 on 12,288 MiB weights!
            let tmp_gguf_512 = std::env::temp_dir().join(format!(
                "equinox_c11_gguf512_{}.gguf",
                uuid::Uuid::new_v4()
            ));
            {
                let mut hdr512 = Vec::new();
                hdr512.extend_from_slice(b"GGUF");
                hdr512.extend_from_slice(&3u32.to_le_bytes());
                hdr512.extend_from_slice(&0u64.to_le_bytes());
                hdr512.extend_from_slice(&1u64.to_le_bytes());
                let key = b"llama.block_count";
                hdr512.extend_from_slice(&(key.len() as u64).to_le_bytes());
                hdr512.extend_from_slice(key);
                hdr512.extend_from_slice(&4u32.to_le_bytes()); // u32
                hdr512.extend_from_slice(&512u32.to_le_bytes());
                std::fs::write(&tmp_gguf_512, &hdr512).unwrap();
            }
            for gl in [104i32, 256i32] {
                let known_vram = EquinoxConfig::managed_max_vram_weights_mb(
                    gl,
                    16_384u64.saturating_sub(1536),
                    12_288,
                    Some(&tmp_gguf_512.to_string_lossy()),
                );
                let unk_vram = EquinoxConfig::managed_max_vram_weights_mb(
                    gl,
                    16_384u64.saturating_sub(1536),
                    12_288,
                    Some(&tmp_unknown.to_string_lossy()),
                );
                let known_min_ram = 3072u64.max(12_288u64.saturating_sub(known_vram).saturating_add(2048));
                let unk_min_ram = 3072u64.max(12_288u64.saturating_sub(unk_vram).saturating_add(2048));
                assert!(
                    unk_min_ram >= known_min_ram,
                    "C10-L03: Unknown GGUF min RAM ({unk_min_ram}) MUST be >= known 512-block min RAM ({known_min_ram}) at gpu_layers={gl}!"
                );
            }
            let _ = std::fs::remove_file(&tmp_gguf_512);
            let mut m9_unk = EquinoxConfig::default();
            m9_unk.local_engine.mode = "managed_llama_server".into();
            m9_unk.local_engine.gpu_layers = 1;
            m9_unk.local_engine.model_path = Some(tmp_unknown.to_string_lossy().to_string());
            assert!(
                m9_unk.estimated_ram_spill_mb(Some(16_384)) >= 9,
                "M9: End-to-end estimated_ram_spill_mb MUST NOT return 0 for gpu_layers=1 on 16 GiB GPU!"
            );
            assert_eq!(m9_unk.estimated_model_placement(Some(16_384)), ModelPlacement::VramRam);
            let _ = std::fs::remove_file(&tmp_unknown);

            // Real GGUF v3 header with `llama.block_count = 32` (10 MiB file + exact 6 GiB calculation):
            let tmp_gguf = std::env::temp_dir().join(format!(
                "equinox_c8_m9_gguf32_{}.gguf",
                uuid::Uuid::new_v4()
            ));
            let mut hdr = Vec::new();
            hdr.extend_from_slice(b"GGUF");
            hdr.extend_from_slice(&3u32.to_le_bytes()); // version 3
            hdr.extend_from_slice(&0u64.to_le_bytes()); // tensor_count
            hdr.extend_from_slice(&1u64.to_le_bytes()); // kv_count = 1
            let key = b"llama.block_count";
            hdr.extend_from_slice(&(key.len() as u64).to_le_bytes());
            hdr.extend_from_slice(key);
            hdr.extend_from_slice(&4u32.to_le_bytes()); // GGUF_TYPE_UINT32
            hdr.extend_from_slice(&32u32.to_le_bytes()); // 32 blocks
            {
                use std::io::Write;
                let mut f = std::fs::File::create(&tmp_gguf).unwrap();
                f.write_all(&hdr).unwrap();
                f.set_len(10 * 1024 * 1024).unwrap();
            }
            assert_eq!(EquinoxConfig::read_gguf_block_count(&tmp_gguf), Some(32));
            let max_vram_1 = EquinoxConfig::managed_max_vram_weights_mb(
                1,
                16_384u64.saturating_sub(1536),
                6144,
                Some(&tmp_gguf.to_string_lossy()),
            );
            let spill_1_6gb = 6144u64.saturating_sub(max_vram_1);
            assert!(
                (5800..=6100).contains(&spill_1_6gb),
                "M9: 32-layer GGUF (6 GiB) at gpu_layers=1 MUST keep ~32/33 in RAM (~5958 MiB)! got={spill_1_6gb}"
            );
            let mut m9_meta = EquinoxConfig::default();
            m9_meta.local_engine.mode = "managed_llama_server".into();
            m9_meta.local_engine.gpu_layers = 1;
            m9_meta.local_engine.model_path = Some(tmp_gguf.to_string_lossy().to_string());
            assert!(m9_meta.estimated_ram_spill_mb(Some(16_384)) >= 9);
            assert_eq!(m9_meta.estimated_model_placement(Some(16_384)), ModelPlacement::VramRam);
            m9_meta.local_engine.gpu_layers = 33;
            assert_eq!(m9_meta.estimated_ram_spill_mb(Some(16_384)), 0);
            assert_eq!(m9_meta.estimated_model_placement(Some(16_384)), ModelPlacement::VramOnly);
            let _ = std::fs::remove_file(&tmp_gguf);
        }

        // R2-MAG: Hashed Magnitude model IDs resolve via cached `/models` label for accurate placement
        let mut labels = std::collections::BTreeMap::new();
        labels.insert("local:source-q4_k_m:18dee0193217".to_string(), "qwen3.5:9b".to_string());
        cache_magnitude_model_labels(&labels);
        assert_eq!(
            resolve_magnitude_model_label("local:source-q4_k_m:18dee0193217").as_deref(),
            Some("qwen3.5:9b")
        );
        let mut r2_mag_cfg = EquinoxConfig::default();
        r2_mag_cfg.local_engine.coder_backend = Some("magnitude".into());
        r2_mag_cfg.local_engine.coder_endpoint = Some("http://127.0.0.1:10100/inference/v1".into());
        r2_mag_cfg.local_engine.coder_model = Some("local:source-q4_k_m:18dee0193217".into());
        assert_eq!(
            r2_mag_cfg.estimated_model_placement(Some(16_384)),
            ModelPlacement::VramRam,
            "R2-MAG: Magnitude local:... ID resolved to qwen3.5:9b MUST report VramRam, not Unknown!"
        );

        // R3-MAG: Parse live `magnitude models recommend --json` v0.3.40 schema
        let rec_fixture = serde_json::json!({
            "models": [
                {
                    "base": "nemotron-3.5-bolt-e4b",
                    "meetsTarget": true,
                    "model": {
                        "modelId": "hf:nvidia/Nemotron-3.5-Bolt-E4B-Q4_K_M.gguf",
                        "storageBytes": 7908810560u64,
                        "presentation": { "displayName": "Nemotron 3.5 Bolt E4B", "variantLabel": "Q4" },
                        "explore": {
                            "intelligence": 16,
                            "parameterization": { "architecture": "dense", "totalParameters": 7520000000u64 },
                            "drafter": { "method": { "_tag": "DFlash" } }
                        },
                        "servingState": {
                            "speculativeMethod": { "_tag": "DFlash" },
                            "assessment": {
                                "_tag": "Fits",
                                "served": { "contextLength": 65536 },
                                "memory": { "requiredSystemMemoryBytes": 1914978985u64 },
                                "residency": {
                                    "_tag": "Resident",
                                    "performance": { "samples": [{ "estimatedTokensPerSecond": 13.7 }] }
                                }
                            }
                        }
                    }
                },
                {
                    "base": "qwen3.8-flash-next",
                    "meetsTarget": false,
                    "model": {
                        "modelId": "hf:ISTA-DASLab/Qwen3.8-Flash-Next-Q2_0.gguf",
                        "storageBytes": 70100000000u64,
                        "presentation": { "displayName": "Qwen3.8 Flash Next", "variantLabel": "Q2" },
                        "explore": {
                            "intelligence": 53,
                            "parameterization": {
                                "architecture": "mixtureOfExperts",
                                "totalParameters": 180000000000u64,
                                "activeParameters": 6000000000u64
                            }
                        },
                        "servingState": {
                            "speculativeMethod": { "_tag": "Mtp" },
                            "assessment": {
                                "_tag": "Fits",
                                "served": { "contextLength": 262144 },
                                "memory": { "requiredSystemMemoryBytes": 6900000000u64 },
                                "residency": {
                                    "_tag": "Streamed",
                                    "performance": { "samples": [{ "estimatedTokensPerSecond": 3.48 }] }
                                }
                            }
                        }
                    }
                },
                {
                    "base": "too-huge-model",
                    "meetsTarget": false,
                    "model": {
                        "modelId": "hf:huge/model.gguf",
                        "servingState": { "assessment": { "_tag": "DoesNotFit" } }
                    }
                }
            ]
        });
        let parsed_recs = parse_magnitude_recommendations_json(&rec_fixture);
        assert_eq!(parsed_recs.len(), 2, "R3-MAG: DoesNotFit entry must be skipped");
        assert_eq!(parsed_recs[0].base, "nemotron-3.5-bolt-e4b");
        assert!(parsed_recs[0].meets_target);
        assert_eq!(parsed_recs[0].speculative_method.as_deref(), Some("DFlash"));
        assert_eq!(parsed_recs[0].residency_tag.as_deref(), Some("Resident"));
        assert_eq!(parsed_recs[1].speculative_method.as_deref(), Some("MTP"));
        assert!(parsed_recs[1].is_moe);
        assert_eq!(parsed_recs[1].residency_tag.as_deref(), Some("Streamed"));
    }

    #[test]
    fn test_human_project_name_cases() {
        assert_eq!(
            human_project_name("v", Some(r"C:\Users\Alice\Documents\Codex\2026-12-18\v")),
            "Codex · 2026-12-18 (v)"
        );
        assert_eq!(
            human_project_name(
                "eq_smoke_20261219_154016",
                Some(r"D:\Dev\ai-storage\scratch\eq_smoke_20261219_154016")
            ),
            "Scratch · Smoke test"
        );
        assert_eq!(
            human_project_name("web", Some(r"D:\Dev\outfight\Equinox\web")),
            "Equinox"
        );
        assert_eq!(
            human_project_name("Hearthbar", Some("D:/Dev/games/Hearthbar")),
            "Hearthbar"
        );
        assert_eq!(human_project_name("", None), "Sessões gerais");
        assert_eq!(human_project_name("===", None), "Sessões gerais");
        assert_eq!(human_project_name("---", None), "Sessões gerais");
        assert_eq!(
            human_project_name("x", Some(r"C:\Users\Alice\Projects\MyApp\x")),
            "MyApp (x)"
        );
    }

    #[test]
    fn test_magnitude_reasoning_effort_selection_and_cold_fallback() {
        let qwen_efforts = vec!["none".into(), "low".into(), "high".into(), "xhigh".into()];
        assert_eq!(
            select_min_coding_reasoning_effort(&qwen_efforts).as_deref(),
            Some("none")
        );
        let muse_efforts = vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()];
        assert_eq!(
            select_min_coding_reasoning_effort(&muse_efforts).as_deref(),
            Some("low")
        );
        let custom_efforts = vec!["xhigh".into()];
        assert_eq!(
            select_min_coding_reasoning_effort(&custom_efforts).as_deref(),
            Some("xhigh")
        );
        assert_eq!(select_min_coding_reasoning_effort(&[]), None);

        // Cold-start fallback for uncached model IDs
        let uncached_muse =
            "hf:joaoalvarenga/Muse-Glimmer-1.5-30B-GGUF-uncensored/Muse-Glimmer-1.5-30B-INT4-Q4_K-uncensored.gguf";
        assert_eq!(
            resolve_magnitude_coding_reasoning_effort(uncached_muse).as_deref(),
            Some("low")
        );
        let uncached_qwen =
            "hf:ISTA-DASLab/Qwen4-35B-A3B-GSQ-RCO-GGUF/Qwen4-35B-A3B-GSQ-RCO-IQ2_S-00001-of-00002.gguf";
        assert_eq!(
            resolve_magnitude_coding_reasoning_effort(uncached_qwen).as_deref(),
            Some("none")
        );

        // Cached metadata overrides fallback (including explicit None for non-reasoning models)
        let mut efforts = std::collections::BTreeMap::new();
        efforts.insert("test-muse-cached-id".to_string(), Some("low".to_string()));
        efforts.insert("test-non-reasoning-id".to_string(), None);
        cache_magnitude_model_efforts(&efforts);
        assert_eq!(
            resolve_magnitude_coding_reasoning_effort("test-muse-cached-id").as_deref(),
            Some("low")
        );
        assert_eq!(
            resolve_magnitude_coding_reasoning_effort("test-non-reasoning-id"),
            None
        );
    }
}
