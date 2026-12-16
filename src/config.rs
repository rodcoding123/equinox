use anyhow::{Context, Result};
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalEngineConfig {
    /// "auto" | "external" | "managed_llama_server"
    pub mode: String,
    pub endpoint: String,
    pub model: String,
    pub api_key: Option<String>,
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
                api_key: None,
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
        Self::home_dir().join("config.toml")
    }

    pub fn db_path() -> PathBuf {
        Self::home_dir().join("equinox.db")
    }

    pub fn load_or_init() -> Result<Self> {
        let dir = Self::home_dir();
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("Failed to create Equinox home dir {}", dir.display()))?;

        let path = Self::config_path();
        if path.exists() {
            let raw = std::fs::read_to_string(&path)
                .with_context(|| format!("Failed to read config {}", path.display()))?;
            let cfg: EquinoxConfig = toml::from_str(&raw)
                .with_context(|| format!("Invalid TOML in {}", path.display()))?;
            Ok(cfg)
        } else {
            let cfg = Self::default();
            cfg.save()?;
            Ok(cfg)
        }
    }

    pub fn save(&self) -> Result<()> {
        let dir = Self::home_dir();
        std::fs::create_dir_all(&dir)?;
        let path = Self::config_path();
        let content = toml::to_string_pretty(self)?;
        std::fs::write(&path, content)
            .with_context(|| format!("Failed to write config {}", path.display()))?;
        Ok(())
    }

    pub fn base_url(&self) -> String {
        format!("http://{}:{}", self.server.host, self.server.port)
    }

    /// Estimates how many MiB of system RAM this local model will spill outside GPU VRAM.
    /// 100%-VRAM models (e.g. 6–13 GB on a 16 GB GPU) return 0 MiB spill, while hybrid
    /// CPU+GPU models (e.g. Qwen4-35B GGUF + PLE table = ~29 GB on 16 GB VRAM) return
    /// the real overflow so the RAM guard protects Windows from hitting 100% RAM / swap freeze.
    pub fn estimated_ram_spill_mb(&self, vram_total_mb: Option<u64>) -> u64 {
        let mut weights_bytes = 0u64;
        if let Some(p) = self.local_engine.model_path.as_deref() {
            if let Ok(meta) = std::fs::metadata(p) {
                weights_bytes = weights_bytes.saturating_add(meta.len());
            }
        }
        if let Some(p) = self.local_engine.ple_path.as_deref() {
            if let Ok(meta) = std::fs::metadata(p) {
                weights_bytes = weights_bytes.saturating_add(meta.len());
            }
        }
        if weights_bytes == 0 || self.local_engine.mode != "managed_llama_server" {
            return 0;
        }
        let weights_mb = weights_bytes / (1024 * 1024);
        // Reserve ~1.5 GiB of VRAM for KV cache + Windows desktop compositor
        let usable_vram_mb = vram_total_mb.unwrap_or(0).saturating_sub(1536);
        weights_mb.saturating_sub(usable_vram_mb)
    }

    /// Effective minimum free system RAM (MiB) required to safely cold-start the configured local model.
    pub fn effective_min_free_ram_mb(&self, vram_total_mb: Option<u64>) -> u64 {
        let base = self.routing.min_free_ram_mb.max(1024);
        let spill = self.estimated_ram_spill_mb(vram_total_mb);
        if spill > 0 {
            // Hybrid GPU+RAM model needs the spill size + 2 GiB OS breathing room
            base.max(spill.saturating_add(2048))
        } else {
            base
        }
    }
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

pub fn which_binary(name: &str) -> Option<PathBuf> {
    let candidate = Path::new(name);
    if candidate.is_absolute() && candidate.exists() {
        return Some(candidate.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    let exts: Vec<&str> = if cfg!(windows) {
        vec!["", ".exe", ".cmd", ".bat", ".ps1"]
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
            if full.is_file() {
                return Some(full);
            }
        }
    }
    None
}
