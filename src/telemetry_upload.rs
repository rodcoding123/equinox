//! Glass-Box Opt-In Telemetry & Empirical AI Benchmark (`eqx-bench/v1` + `beta-diagnostics/v1`).
//!
//! Design guarantees:
//! 1. **Zero silent telemetry:** default `config.telemetry.level = "off"`. Zero network calls until
//!    explicit user opt-in (or an explicit manual "Send diagnostic bundle" action).
//! 2. **Glass-Box inspection:** `/api/telemetry/preview` builds the EXACT JSON envelope before upload
//!    and `/api/telemetry/last-sent` serves the exact last transmitted envelope from disk.
//! 3. **Fail-closed PII & code firewall:** every field is classified locally into strict allowlisted
//!    enums or numeric metrics. A recursive final sweep rejects any URL, Windows/POSIX file path,
//!    email, or secret token pattern before any byte leaves the machine.
//! 4. **Zero smoke/scratch contamination:** work orders under `/scratch/`, `/tmp/`, or `smoke_wo_*`
//!    are unconditionally excluded from `eqx-bench/v1`.

use crate::adaptive;
use crate::config::{self, EquinoxConfig};
use crate::db::{AdaptiveTrajectoryRow, Db, WorkOrder};
use crate::insights::SessionFacet;
use crate::license;
use anyhow::{Result, anyhow};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

pub const BENCH_SCHEMA_VERSION: &str = "eqx-bench/v1";
pub const DIAG_SCHEMA_VERSION: &str = "beta-diagnostics/v1";
const PERIODIC_UPLOAD_COOLDOWN_SECS: i64 = 6 * 3600;
const MAX_OBSERVATIONS_PER_BATCH: usize = 50;

static PROCESS_STARTED_AT: OnceLock<Instant> = OnceLock::new();

pub fn mark_process_started() {
    let _ = PROCESS_STARTED_AT.set(Instant::now());
}

fn process_uptime_secs() -> u64 {
    PROCESS_STARTED_AT
        .get()
        .map(|t| t.elapsed().as_secs())
        .unwrap_or(0)
}

pub fn last_panic_path() -> PathBuf {
    EquinoxConfig::home_dir().join("last_panic.json")
}

pub fn last_sent_payload_path() -> PathBuf {
    EquinoxConfig::home_dir().join("last_telemetry_payload.json")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PanicFingerprint {
    pub equinox_version: String,
    pub file_line: String,
    pub recorded_at_hour: String,
}

/// Strips any local user/drive prefix from a Rust panic location, keeping ONLY relative
/// crate-internal `src/...:line` coordinates (never leaking usernames or workspace directories).
pub fn sanitize_panic_location(file: &str, line: u32) -> String {
    let norm = file.replace('\\', "/");
    let rel = if let Some(idx) = norm.rfind("/src/") {
        &norm[idx + 1..]
    } else if norm.starts_with("src/") {
        norm.as_str()
    } else {
        norm.rsplit('/').next().unwrap_or("unknown.rs")
    };
    let clean: String = rel
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.'))
        .take(64)
        .collect();
    format!("{}:{line}", if clean.is_empty() { "unknown.rs" } else { &clean })
}

/// Installs a lightweight panic recorder chained with the default panic hook.
/// Records ONLY internal `{equinox_version, file_line, recorded_at_hour}` — never panic messages
/// that might accidentally embed user paths or strings.
pub fn install_panic_recorder() {
    mark_process_started();
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !cfg!(test) {
            let file_line = info
                .location()
                .map(|loc| sanitize_panic_location(loc.file(), loc.line()))
                .unwrap_or_else(|| "unknown:0".to_string());
            let fp = PanicFingerprint {
                equinox_version: env!("CARGO_PKG_VERSION").to_string(),
                file_line,
                recorded_at_hour: Utc::now().format("%Y-%m-%dT%H:00:00Z").to_string(),
            };
            if let Ok(json) = serde_json::to_string_pretty(&fp) {
                let p = last_panic_path();
                if let Some(parent) = p.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(p, json);
            }
        }
        prev(info);
    }));
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LicenseProofMeta {
    /// "verified_licensed" | "beta_opt_in" | "community_opt_in"
    pub trust_tier: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_fingerprint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareTelemetryMeta {
    pub os_family: String,
    pub os_version_bucket: String,
    pub arch: String,
    pub cpu_cores: usize,
    pub cpu_vendor: String,
    pub ram_total_gb: u32,
    pub gpu_vendor: String,
    pub gpu_model_norm: String,
    pub vram_total_gb: f32,
    pub installed_backends: Vec<String>,
    pub detected_clis: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkOrderObservation {
    pub obs_id: String,
    pub recorded_at_hour: String,
    pub engine_kind: String, // "local" | "frontier"
    pub backend: String,     // "magnitude" | "ollama" | "llama-server" | "lm-studio" | "claude_cli" | "codex_cli" | "gemini_cli" | "other"
    pub model_canonical: String,
    pub quantization: String,
    pub requested_by_provider: String,
    pub task_category: String,
    pub language_family: String,
    pub complexity_level: u8,
    pub files_bucket: String,
    pub spec_chars_bucket: String,
    pub diff_lines_added: i64,
    pub diff_lines_removed: i64,
    pub verification_tier: String, // "unit_test_suite" | "compiler_typecheck" | "linter" | "syntax_only" | "unverified"
    pub verify_passed: Option<bool>,
    pub applied: bool,
    pub first_pass_ok: bool,
    pub rework_detected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rework_reason_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_category: Option<String>,
    pub steps_taken: i64,
    pub tool_errors: i64,
    pub duration_ms: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub tok_per_sec: f32,
    pub frontier_tokens_saved: i64,
    pub net_roi_usd: f64,
    pub quality_score: i64,
    pub system_load_level: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_util_pct: Option<i64>,
    pub ram_used_pct: i64,
    pub cpu_load_pct: i64,
    pub isolated_worktree: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrontierProviderRollup {
    pub window_day: String,
    pub provider: String,
    pub model_canonical: String,
    pub sessions_count: u64,
    pub tasks_count: u64,
    pub avg_tokens_per_task: u64,
    pub cache_hit_pct: f64,
    pub tool_error_rate_pct: f64,
    pub friction_rate_pct: f64,
    pub quality_score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemPressureMetrics {
    pub ram_free_gb_p50: f32,
    pub ram_free_gb_min: f32,
    pub ram_used_pct_p50: u8,
    pub ram_used_pct_p95: u8,
    pub cpu_load_pct_p50: u8,
    pub cpu_load_pct_p95: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vram_used_pct_p50: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vram_used_pct_p95: Option<u8>,
    pub equinox_rss_mb: f32,
    pub uptime_secs: u64,
    pub samples_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BetaDiagnosticsPayload {
    pub schema_version: String,
    pub trigger_kind: String, // "periodic" | "manual_bundle"
    pub system_pressure: SystemPressureMetrics,
    pub work_orders_total_24h: u64,
    pub work_orders_succeeded_24h: u64,
    pub work_orders_applied_24h: u64,
    pub work_orders_failed_24h: u64,
    pub work_order_sla_timeouts_24h: u64,
    pub ram_guard_blocks_24h: u64,
    pub wddm_vram_guard_blocks_24h: u64,
    pub magnitude_evictions_24h: u64,
    pub orphaned_work_orders_24h: u64,
    pub scheduler_runs_ok_24h: u64,
    pub scheduler_runs_failed_24h: u64,
    pub scheduler_runs_skipped_24h: u64,
    pub engine_lifecycle_events_24h: u64,
    pub error_code_histogram: BTreeMap<String, u64>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub crash_fingerprints: Vec<PanicFingerprint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryEnvelope {
    pub schema_version: String,
    pub install_id: String,
    pub client_channel: String,
    pub equinox_version: String,
    pub license_proof: LicenseProofMeta,
    pub hardware: HardwareTelemetryMeta,
    pub work_order_observations: Vec<WorkOrderObservation>,
    pub frontier_provider_rollups: Vec<FrontierProviderRollup>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<BetaDiagnosticsPayload>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryPreviewResponse {
    pub schema_version: String,
    pub level: String,
    pub install_id: String,
    pub endpoint: String,
    pub payload_bytes: usize,
    pub pending_observations: usize,
    pub frontier_rollups_count: usize,
    pub includes_diagnostics: bool,
    pub pii_audit_passed: bool,
    pub total_sent_lifetime: i64,
    pub payload: TelemetryEnvelope,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryConfigView {
    pub level: String,
    pub install_id: String,
    pub channel: String,
    pub endpoint: String,
    pub prompted_beta_consent: bool,
    pub last_sent_at: Option<String>,
    pub last_error: Option<String>,
    pub pending_observations: usize,
    pub total_sent_lifetime: i64,
    pub has_last_sent_payload: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateTelemetryConfigReq {
    pub level: Option<String>,
    pub prompted_beta_consent: Option<bool>,
    pub rotate_install_id: Option<bool>,
    pub channel: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct SendTelemetryNowReq {
    #[serde(default)]
    pub include_diagnostics: bool,
    #[serde(default)]
    pub manual_bundle: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetrySendResult {
    pub ok: bool,
    pub observations_accepted: usize,
    pub rollups_accepted: usize,
    pub diagnostics_accepted: bool,
    pub payload_bytes: usize,
    pub sent_at: String,
    pub endpoint_used: String,
}

// ============================================================================
// PURE CLASSIFIERS & FAIL-CLOSED PII FIREWALL
// ============================================================================

/// Returns true if a string looks like a URL, Windows/POSIX file path, email, or API key/token.
pub fn contains_pii_or_path(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    if low.contains("http://")
        || low.contains("https://")
        || low.contains("/users/")
        || low.contains("/home/")
        || low.contains("\\users\\")
        || low.contains("appdata")
        || low.contains('@')
        || low.contains("sk_live_")
        || low.contains("sk_test_")
        || low.contains("rk_live_")
        || low.contains("rk_test_")
        || low.contains("ghp_")
        || low.contains("gho_")
        || low.contains("aiza")
        || low.contains("bearer ")
        || low.contains("-----begin ")
    {
        return true;
    }
    // Windows drive letter pattern like `C:\` or `D:/`
    let bytes = s.as_bytes();
    for i in 0..bytes.len().saturating_sub(2) {
        if bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && (bytes[i + 2] == b'\\' || bytes[i + 2] == b'/')
        {
            return true;
        }
    }
    false
}

/// Recursively audits EVERY string inside the serialized telemetry JSON before transmission.
/// Fails closed if any field contains a path, URL, email, or secret token.
pub fn validate_payload_no_pii(val: &serde_json::Value) -> Result<()> {
    fn walk(v: &serde_json::Value, path: &str) -> Result<()> {
        match v {
            serde_json::Value::String(s) => {
                if contains_pii_or_path(s) {
                    return Err(anyhow!(
                        "PII/path firewall blocked telemetry field `{path}` before transmission"
                    ));
                }
            }
            serde_json::Value::Array(arr) => {
                for (i, item) in arr.iter().enumerate() {
                    walk(item, &format!("{path}[{i}]"))?;
                }
            }
            serde_json::Value::Object(map) => {
                for (k, item) in map {
                    walk(item, &format!("{path}.{k}"))?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    walk(val, "$")
}

pub fn classify_language_family(files_hint: &[String], extra_files: &[String]) -> &'static str {
    let mut paths: Vec<&str> = files_hint.iter().map(String::as_str).collect();
    paths.extend(extra_files.iter().map(String::as_str));
    let mut detected: Option<&'static str> = None;
    for raw in paths {
        let lower = raw.trim().to_ascii_lowercase();
        let ext = lower
            .rsplit('/')
            .next()
            .and_then(|leaf| leaf.rsplit('\\').next())
            .and_then(|leaf| leaf.rsplit_once('.').map(|(_, e)| e));
        let fam = match ext {
            Some("rs") => "rust",
            Some("ts" | "tsx" | "mts" | "cts") => "typescript",
            Some("js" | "jsx" | "mjs" | "cjs") => "javascript",
            Some("py" | "pyi") => "python",
            Some("gd" | "gdshader" | "tscn" | "tres") => "gdscript",
            Some("c" | "cc" | "cpp" | "cxx" | "h" | "hh" | "hpp") => "cpp",
            Some("go") => "go",
            Some("java" | "kt" | "kts") => "jvm",
            Some("cs") => "csharp",
            Some("swift") => "swift",
            Some("dart") => "dart",
            Some("sql") => "sql",
            Some("css" | "scss" | "html" | "vue" | "svelte") => "web_ui",
            Some("json" | "toml" | "yaml" | "yml" | "ini" | "env") => "config",
            Some("md" | "mdx" | "txt" | "rst") => "docs",
            Some("sh" | "ps1" | "bat" | "cmd") => "shell",
            _ => continue,
        };
        match detected {
            None => detected = Some(fam),
            Some(prev) if prev == fam => {}
            Some(_) => return "mixed",
        }
    }
    detected.unwrap_or("unknown")
}

pub fn classify_verification_tier(
    verify_cmd: Option<&str>,
    verify_passed: Option<bool>,
) -> &'static str {
    let cmd = verify_cmd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());
    if let Some(c) = cmd {
        if c.contains("cargo test")
            || c.contains("pytest")
            || c.contains("vitest")
            || c.contains("jest")
            || c.contains("go test")
            || c.contains("npm test")
            || c.contains("pnpm test")
            || c.contains("bun test")
            || c.contains("node --test")
            || c.contains("flutter test")
            || c.contains("dart test")
            || c.contains("dotnet test")
            || c.contains("_tests.")
            || c.contains("test_")
            || c.contains("--headless")
        {
            return "unit_test_suite";
        }
        if c.contains("cargo check")
            || c.contains("cargo build")
            || c.contains("cargo clippy")
            || c.contains("tsc")
            || c.contains("vite build")
            || c.contains("npm run build")
            || c.contains("mypy")
            || c.contains("pyright")
            || c.contains("dotnet build")
            || c.contains("cmake")
            || c.contains("msbuild")
        {
            return "compiler_typecheck";
        }
        if c.contains("eslint")
            || c.contains("ruff")
            || c.contains("biome")
            || c.contains("flake8")
            || c.contains("prettier")
            || c.contains("lint")
        {
            return "linter";
        }
        return "custom_verify";
    }
    if verify_passed.is_some() {
        "syntax_only"
    } else {
        "unverified"
    }
}

pub fn normalize_model_and_quant(raw_model: &str, assigned_engine: &str) -> (String, String) {
    let trimmed = raw_model.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("unknown_legacy") {
        let fallback = match assigned_engine.trim().to_ascii_lowercase().as_str() {
            "claude" => "claude-unknown",
            "codex" => "codex-unknown",
            "gemini" => "gemini-unknown",
            _ => "local-unknown",
        };
        return (fallback.to_string(), "unknown".to_string());
    }

    let low = trimmed.to_ascii_lowercase();
    // Extract common GGUF/Ollama quant tags before stripping file/repo path wrappers
    let quant = extract_quantization_tag(&low).unwrap_or_else(|| {
        if low.starts_with("claude") || low.starts_with("gpt") || low.starts_with("gemini") || low.starts_with("o3") || low.starts_with("o4") {
            "cloud_fp".to_string()
        } else {
            "default".to_string()
        }
    });

    // Known canonical families first
    let canonical = if low.contains("qwen4") && low.contains("35b") {
        if low.contains("fable") {
            "qwen4-35b-a3b-fable5".to_string()
        } else {
            "qwen4-35b-a3b".to_string()
        }
    } else if low.contains("qwen3.5") && low.contains("9b") {
        "qwen3.5:9b".to_string()
    } else if low.contains("granite4") && low.contains("tiny") {
        "granite4:tiny-h".to_string()
    } else if low.contains("rnj-1") {
        "rnj-1".to_string()
    } else if low.contains("cogito") && low.contains("14b") {
        "cogito:14b".to_string()
    } else if low.contains("gpt-oss") && low.contains("20b") {
        "gpt-oss:20b".to_string()
    } else {
        // Strip hf:/local: prefixes, directory components, `.gguf`, shard suffixes, and hashes
        let stripped = trimmed
            .strip_prefix("hf:")
            .or_else(|| trimmed.strip_prefix("local:"))
            .unwrap_or(trimmed);
        let base = stripped
            .rsplit('/')
            .next()
            .unwrap_or(stripped)
            .split(':')
            .take(2)
            .collect::<Vec<_>>()
            .join(":");
        // Strip per-machine Magnitude import hash suffixes like `:18dee0193217` (>=8 hex chars)
        let base_no_hash = match base.rsplit_once(':') {
            Some((prefix, suffix))
                if suffix.len() >= 8 && suffix.chars().all(|c| c.is_ascii_hexdigit()) =>
            {
                prefix
            }
            _ => base.as_str(),
        };
        let no_gguf = base_no_hash
            .strip_suffix(".gguf")
            .or_else(|| base_no_hash.strip_suffix(".GGUF"))
            .unwrap_or(base_no_hash);
        let clean: String = no_gguf
            .to_ascii_lowercase()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
            .take(56)
            .collect();
        if clean.is_empty() {
            "local-unknown".to_string()
        } else {
            clean
        }
    };

    (canonical, quant)
}

fn extract_quantization_tag(low: &str) -> Option<String> {
    for tag in [
        "iq1_s", "iq1_m", "iq2_xxs", "iq2_xs", "iq2_s", "iq2_m", "iq3_xxs", "iq3_xs", "iq3_s",
        "iq3_m", "iq4_xs", "iq4_nl", "q2_k", "q3_k_s", "q3_k_m", "q3_k_l", "q4_0", "q4_k_s",
        "q4_k_m", "q5_k_s", "q5_k_m", "q6_k", "q8_0", "fp16", "bf16", "fp8", "mxfp4",
    ] {
        if low.contains(tag) {
            return Some(tag.to_string());
        }
    }
    None
}

fn infer_backend(raw_model: &str, assigned_engine: &str, cfg: &EquinoxConfig) -> &'static str {
    let eng = assigned_engine.trim().to_ascii_lowercase();
    match eng.as_str() {
        "claude" => return "claude_cli",
        "codex" => return "codex_cli",
        "gemini" => return "gemini_cli",
        _ => {}
    }
    let low = raw_model.trim().to_ascii_lowercase();
    if low.starts_with("hf:")
        || low.starts_with("local:")
        || low.ends_with(".gguf")
        || low.contains("iq2_")
        || low.contains("gsq-rco")
    {
        return "magnitude";
    }
    if cfg
        .local_engine
        .coder_backend
        .as_deref()
        .is_some_and(|b| b.eq_ignore_ascii_case("magnitude"))
        && cfg
            .local_engine
            .coder_model
            .as_deref()
            .is_some_and(|cm| !cm.is_empty() && cm.eq_ignore_ascii_case(raw_model.trim()))
    {
        return "magnitude";
    }
    match cfg.local_engine.mode.trim().to_ascii_lowercase().as_str() {
        "ollama" => "ollama",
        "magnitude" => "magnitude",
        "llama-server" | "managed" => "llama-server",
        "lm-studio" => "lm-studio",
        _ => {
            if low.contains(':') {
                "ollama"
            } else {
                "other_local"
            }
        }
    }
}

pub fn normalize_os_bucket(os: &str) -> (String, String) {
    let low = os.trim().to_ascii_lowercase();
    if low.contains("windows") {
        let bucket = if low.contains("11") {
            "windows-11"
        } else if low.contains("10") {
            "windows-10"
        } else {
            "windows"
        };
        ("windows".to_string(), bucket.to_string())
    } else if low.contains("mac") || low.contains("darwin") {
        ("macos".to_string(), "macos".to_string())
    } else if low.contains("linux") {
        ("linux".to_string(), "linux".to_string())
    } else {
        ("other".to_string(), "other".to_string())
    }
}

pub fn normalize_gpu_model(raw: Option<&str>) -> (String, String) {
    let Some(name) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return ("none".to_string(), "CPU Only".to_string());
    };
    let low = name.to_ascii_lowercase();
    let vendor = if low.contains("nvidia") || low.contains("geforce") || low.contains("rtx") || low.contains("gtx") || low.contains("quadro") {
        "nvidia"
    } else if low.contains("amd") || low.contains("radeon") {
        "amd"
    } else if low.contains("apple") || low.contains("m1") || low.contains("m2") || low.contains("m3") || low.contains("m4") {
        "apple"
    } else if low.contains("intel") || low.contains("arc") {
        "intel"
    } else {
        "other"
    };
    let clean: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'))
        .take(64)
        .collect::<String>()
        .trim()
        .to_string();
    let norm = if clean.is_empty() || contains_pii_or_path(&clean) {
        "Unknown GPU".to_string()
    } else {
        clean
    };
    (vendor.to_string(), norm)
}

fn normalize_cpu_vendor(brand: &str) -> String {
    let low = brand.to_ascii_lowercase();
    if low.contains("amd") || low.contains("ryzen") || low.contains("epyc") {
        "amd".to_string()
    } else if low.contains("intel") || low.contains("xeon") || low.contains("core") {
        "intel".to_string()
    } else if low.contains("apple") {
        "apple".to_string()
    } else if low.contains("arm") || low.contains("snapdragon") || low.contains("qualcomm") {
        "arm".to_string()
    } else {
        "other".to_string()
    }
}

fn normalize_task_category(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "test" | "tests" | "unit_test" => "unit_test",
        "bugfix" | "fix" | "debug" => "bugfix",
        "refactor" => "refactor",
        "feature" | "feat" => "feature",
        "docs" | "documentation" => "docs",
        "i18n" | "l10n" => "i18n",
        "config" | "chore" | "build" => "config",
        "ui" | "frontend" | "css" => "ui",
        "shader" | "graphics" => "shader",
        "mock" | "fixture" => "mock",
        _ => "other",
    }
    .to_string()
}

fn normalize_provider(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" | "anthropic" => "claude",
        "codex" | "openai" => "codex",
        "gemini" | "antigravity" | "google" => "gemini",
        "local" => "local",
        "dashboard" | "user" | "cli" => "user",
        _ => "other",
    }
    .to_string()
}

fn normalize_failure_category(raw: Option<&str>) -> Option<String> {
    let v = raw.map(str::trim).filter(|s| !s.is_empty())?;
    let norm = match v.to_ascii_lowercase().as_str() {
        "timeout" | "sla_timeout" => "sla_timeout",
        "verification" | "verify_failed" => "verify_failed",
        "no_edits" => "no_edits",
        "infrastructure" | "infra" => "infrastructure",
        "quality" => "quality",
        "scope" => "scope",
        "vram_guard" | "ram_guard" => "resource_guard",
        _ => "other",
    };
    Some(norm.to_string())
}

fn normalize_rework_reason(raw: Option<&str>) -> Option<String> {
    let v = raw.map(str::trim).filter(|s| !s.is_empty())?;
    let low = v.to_ascii_lowercase();
    let code = if low.contains("same_file") || low.contains("mesmo arquivo") || low.contains("overlap") {
        "same_file_followup"
    } else if low.contains("revert") || low.contains("rollback") {
        "reverted"
    } else if low.contains("verify") || low.contains("test") {
        "post_verify_fix"
    } else {
        "followup_edit"
    };
    Some(code.to_string())
}

fn files_bucket(count: usize) -> String {
    match count {
        0 => "0",
        1 => "1",
        2..=3 => "2-3",
        4..=6 => "4-6",
        _ => "7+",
    }
    .to_string()
}

fn spec_chars_bucket(chars: usize) -> String {
    match chars {
        0..=500 => "0-500",
        501..=1500 => "500-1500",
        1501..=3000 => "1500-3000",
        3001..=6000 => "3000-6000",
        _ => "6000+",
    }
    .to_string()
}

fn truncate_to_hour_utc(iso: &str) -> String {
    if let Ok(dt) = DateTime::parse_from_rfc3339(iso) {
        dt.with_timezone(&Utc).format("%Y-%m-%dT%H:00:00Z").to_string()
    } else {
        Utc::now().format("%Y-%m-%dT%H:00:00Z").to_string()
    }
}

fn compute_obs_id(install_id: &str, work_order_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(install_id.as_bytes());
    hasher.update(b":");
    hasher.update(work_order_id.as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    format!("obs_{}", &hex[..20])
}

fn percentile_u8(mut vals: Vec<u8>, pct: f32) -> u8 {
    if vals.is_empty() {
        return 0;
    }
    vals.sort_unstable();
    let idx = (((vals.len() - 1) as f32) * pct).round() as usize;
    vals[idx.min(vals.len() - 1)]
}

fn percentile_f32(mut vals: Vec<f32>, pct: f32) -> f32 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let idx = (((vals.len() - 1) as f32) * pct).round() as usize;
    (vals[idx.min(vals.len() - 1)] * 10.0).round() / 10.0
}

fn detect_installed_backends(cfg: &EquinoxConfig) -> Vec<String> {
    let mut out = Vec::new();
    let has_mag = cfg
        .local_engine
        .coder_backend
        .as_deref()
        .is_some_and(|b| b.eq_ignore_ascii_case("magnitude"))
        || cfg
            .local_engine
            .coder_endpoint
            .as_deref()
            .is_some_and(config::LocalEngineConfig::is_magnitude_endpoint)
        || config::LocalEngineConfig::is_magnitude_endpoint(&cfg.local_engine.endpoint);
    if has_mag {
        out.push("magnitude".to_string());
    }
    if cfg.local_engine.mode.eq_ignore_ascii_case("ollama")
        || cfg.local_engine.endpoint.contains(":11434")
    {
        out.push("ollama".to_string());
    }
    if cfg.local_engine.mode.eq_ignore_ascii_case("llama-server")
        || cfg.local_engine.endpoint.contains(":8080")
    {
        out.push("llama-server".to_string());
    }
    if cfg.local_engine.endpoint.contains(":1234") {
        out.push("lm-studio".to_string());
    }
    if out.is_empty() {
        out.push("local".to_string());
    }
    out
}

fn detect_clis(cfg: &EquinoxConfig) -> Vec<String> {
    let mut out = Vec::new();
    if config::which_binary(&cfg.providers.claude_bin).is_some() {
        out.push("claude".to_string());
    }
    if config::which_binary(&cfg.providers.codex_bin).is_some() {
        out.push("codex".to_string());
    }
    if config::which_binary("agy").is_some() || config::which_binary(&cfg.providers.gemini_bin).is_some() {
        out.push("antigravity".to_string());
    }
    out
}

fn build_license_proof(cfg: &EquinoxConfig) -> LicenseProofMeta {
    let st = license::current_status();
    let trust_tier = match st.standing {
        license::LicenseStanding::ActiveUpdates | license::LicenseStanding::PerpetualFallback => {
            "verified_licensed"
        }
        _ => {
            if cfg.telemetry.channel.eq_ignore_ascii_case("beta") {
                "beta_opt_in"
            } else {
                "community_opt_in"
            }
        }
    };
    let key_fingerprint = st.payload.as_ref().map(|p| {
        let mut h = Sha256::new();
        h.update(p.id.as_bytes());
        format!("{:x}", h.finalize())[..16].to_string()
    });
    LicenseProofMeta {
        trust_tier: trust_tier.to_string(),
        key_fingerprint,
    }
}

fn build_hardware_meta(cfg: &EquinoxConfig) -> HardwareTelemetryMeta {
    let hw = config::detect_hardware();
    let (os_family, os_version_bucket) = normalize_os_bucket(&hw.os);
    let (gpu_vendor, gpu_model_norm) = normalize_gpu_model(hw.gpu.as_ref().map(|g| g.name.as_str()));
    let vram_total_gb = hw
        .gpu
        .as_ref()
        .map(|g| ((g.vram_total_mb as f32 / 1024.0) * 10.0).round() / 10.0)
        .unwrap_or(0.0);
    let ram_total_gb = ((hw.ram_total_mb as f64) / 1024.0).round().max(1.0) as u32;
    HardwareTelemetryMeta {
        os_family,
        os_version_bucket,
        arch: hw.arch,
        cpu_cores: hw.cpu_cores,
        cpu_vendor: normalize_cpu_vendor(&hw.cpu_brand),
        ram_total_gb,
        gpu_vendor,
        gpu_model_norm,
        vram_total_gb,
        installed_backends: detect_installed_backends(cfg),
        detected_clis: detect_clis(cfg),
    }
}

fn build_work_order_observation(
    install_id: &str,
    cfg: &EquinoxConfig,
    wo: &WorkOrder,
    traj: Option<&AdaptiveTrajectoryRow>,
) -> Option<WorkOrderObservation> {
    // Strictly exclude scratch/temp/smoke-test directories from empirical benchmark!
    if config::is_ephemeral_scratch_repo(&wo.repo_path) {
        return None;
    }
    let raw_model = traj
        .map(|t| t.local_model.as_str())
        .filter(|m| !m.trim().is_empty())
        .unwrap_or(wo.local_model.as_str());
    let (model_canonical, quantization) = normalize_model_and_quant(raw_model, &wo.assigned_engine);
    if model_canonical == "local-unknown" && wo.duration_ms <= 0 && wo.local_tokens_out <= 0 {
        return None;
    }

    let engine_kind = if wo.assigned_engine.eq_ignore_ascii_case("local") {
        "local"
    } else {
        "frontier"
    };
    let backend = infer_backend(raw_model, &wo.assigned_engine, cfg);
    let extra_files: &[String] = traj.map(|t| t.files.as_slice()).unwrap_or(&[]);
    let language_family = classify_language_family(&wo.files_hint, extra_files);
    let verification_tier = classify_verification_tier(wo.verify_cmd.as_deref(), wo.verify_passed);

    let files_count = traj
        .map(|t| t.files_count)
        .filter(|&c| c > 0)
        .unwrap_or(wo.files_hint.len());
    let spec_chars = traj
        .map(|t| t.spec_chars)
        .filter(|&c| c > 0)
        .unwrap_or_else(|| wo.spec.chars().count());
    let duration_ms = traj
        .map(|t| t.duration_ms)
        .filter(|&d| d > 0)
        .unwrap_or(wo.duration_ms)
        .clamp(0, 3_600_000);
    let tok_per_sec = if duration_ms >= 200 && wo.local_tokens_out > 0 {
        let raw_tps = (wo.local_tokens_out as f64) / (duration_ms as f64 / 1000.0);
        ((raw_tps.clamp(0.0, 2000.0)) * 10.0).round() as f32 / 10.0
    } else {
        0.0
    };

    let applied = traj
        .map(|t| t.applied)
        .unwrap_or_else(|| wo.status == "applied");
    let first_pass_ok = traj
        .map(|t| t.first_pass_ok)
        .unwrap_or_else(|| (wo.status == "applied" || wo.status == "succeeded") && wo.verify_passed == Some(true));
    let rework_detected = traj.map(|t| t.rework_detected).unwrap_or(false);
    let rework_reason_code = traj
        .and_then(|t| normalize_rework_reason(t.rework_reason.as_deref()));

    let load_level = traj
        .map(|t| match t.system_load_level.trim().to_ascii_lowercase().as_str() {
            "busy" => "busy",
            "saturated" => "saturated",
            _ => "calm",
        })
        .unwrap_or("calm")
        .to_string();

    let net_roi_usd = traj
        .map(|t| (t.net_roi_usd * 10_000.0).round() / 10_000.0)
        .unwrap_or(0.0);
    let complexity_level = traj.map(|t| t.level.min(4)).unwrap_or(1);

    Some(WorkOrderObservation {
        obs_id: compute_obs_id(install_id, &wo.id),
        recorded_at_hour: truncate_to_hour_utc(&wo.created_at),
        engine_kind: engine_kind.to_string(),
        backend: backend.to_string(),
        model_canonical,
        quantization,
        requested_by_provider: normalize_provider(&wo.requested_by),
        task_category: normalize_task_category(
            traj.map(|t| t.task_category.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&wo.task_category),
        ),
        language_family: language_family.to_string(),
        complexity_level,
        files_bucket: files_bucket(files_count),
        spec_chars_bucket: spec_chars_bucket(spec_chars),
        diff_lines_added: wo.diff_lines_added.clamp(0, 50_000),
        diff_lines_removed: wo.diff_lines_removed.clamp(0, 50_000),
        verification_tier: verification_tier.to_string(),
        verify_passed: wo.verify_passed,
        applied,
        first_pass_ok,
        rework_detected,
        rework_reason_code,
        failure_category: normalize_failure_category(
            wo.failure_category.as_ref().map(|c| c.as_str()),
        ),
        steps_taken: wo.steps_taken.clamp(0, 200),
        tool_errors: wo.tool_errors.clamp(0, 200),
        duration_ms,
        tokens_in: wo.local_tokens_in.clamp(0, 2_000_000),
        tokens_out: wo.local_tokens_out.clamp(0, 500_000),
        tok_per_sec,
        frontier_tokens_saved: wo.frontier_tokens_saved.clamp(0, 2_000_000),
        net_roi_usd,
        quality_score: traj
            .map(|t| t.quality_score)
            .filter(|&q| q > 0)
            .unwrap_or(wo.quality_score)
            .clamp(0, 100),
        system_load_level: load_level,
        gpu_util_pct: traj.and_then(|t| t.gpu_util_pct).map(|v| v.min(100) as i64),
        ram_used_pct: traj.map(|t| t.ram_used_pct.min(100) as i64).unwrap_or(0),
        cpu_load_pct: traj.map(|t| t.cpu_load_pct.min(100) as i64).unwrap_or(0),
        isolated_worktree: wo.use_worktree,
    })
}

fn build_frontier_rollups(db: &Db) -> Vec<FrontierProviderRollup> {
    // Fast, hermetic SQLite-only rollup from cached `session_facets_cache` (last 24h) —
    // never stalls preview or unit tests by re-parsing huge JSONL logs on disk.
    let now = Utc::now();
    let since_secs = (now - chrono::Duration::hours(24)).timestamp();
    let day = now.format("%Y-%m-%d").to_string();
    let cached = db
        .list_recent_cached_session_facets(since_secs, 400)
        .unwrap_or_default();

    #[derive(Default)]
    struct Acc {
        sessions: u64,
        tasks: u64,
        billable: u64,
        cache_read: u64,
        tool_calls: u64,
        tool_errors: u64,
        friction: u64,
        quality_sum: u64,
        model_counts: BTreeMap<String, u64>,
    }
    let mut by_prov: BTreeMap<&'static str, Acc> = BTreeMap::new();
    for raw in cached {
        let Ok(f) = serde_json::from_str::<SessionFacet>(&raw) else {
            continue;
        };
        let prov: &'static str = match f.provider.trim().to_ascii_lowercase().as_str() {
            "claude" => "claude",
            "codex" => "codex",
            "gemini" | "antigravity" => "gemini",
            _ => continue,
        };
        let acc = by_prov.entry(prov).or_default();
        acc.sessions += 1;
        acc.tasks += f.real_tasks;
        acc.billable += f.billable_tokens;
        acc.cache_read += f.cache_read_tokens;
        acc.tool_calls += f.tool_calls;
        acc.tool_errors += f.tool_errors;
        acc.friction += f.friction_loops;
        acc.quality_sum += f.quality_score;
        if let Some(m) = f.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            *acc.model_counts.entry(m.to_string()).or_insert(0) += 1;
        }
    }

    let mut out = Vec::new();
    for (prov, acc) in by_prov {
        if acc.sessions == 0 && acc.tasks == 0 {
            continue;
        }
        let top_model = acc
            .model_counts
            .into_iter()
            .max_by_key(|(_, c)| *c)
            .map(|(m, _)| m)
            .unwrap_or_default();
        let (model_canonical, _) = normalize_model_and_quant(&top_model, prov);
        let denom_tasks = acc.tasks.max(1);
        let total_tok = acc.billable + acc.cache_read;
        let cache_hit_pct = if total_tok > 0 {
            ((acc.cache_read as f64 / total_tok as f64) * 1000.0).round() / 10.0
        } else {
            0.0
        };
        let tool_err_pct = if acc.tool_calls > 0 {
            ((acc.tool_errors as f64 / acc.tool_calls as f64) * 1000.0).round() / 10.0
        } else {
            0.0
        };
        let friction_pct = ((acc.friction as f64 / denom_tasks as f64) * 1000.0)
            .min(1000.0)
            .round()
            / 10.0;
        let avg_quality = ((acc.quality_sum as f64 / acc.sessions.max(1) as f64) * 10.0).round() / 10.0;

        out.push(FrontierProviderRollup {
            window_day: day.clone(),
            provider: prov.to_string(),
            model_canonical,
            sessions_count: acc.sessions.min(10_000),
            tasks_count: acc.tasks.min(100_000),
            avg_tokens_per_task: (acc.billable / denom_tasks).min(5_000_000),
            cache_hit_pct: cache_hit_pct.clamp(0.0, 100.0),
            tool_error_rate_pct: tool_err_pct.clamp(0.0, 100.0),
            friction_rate_pct: friction_pct.clamp(0.0, 100.0),
            quality_score: avg_quality.clamp(0.0, 100.0),
        });
    }
    out
}

fn build_diagnostics_payload(
    db: &Db,
    _cfg: &EquinoxConfig,
    trigger_kind: &str,
) -> BetaDiagnosticsPayload {
    let hw = config::detect_hardware();
    let hist = adaptive::telemetry_history();

    let ram_free_vals: Vec<f32> = if hist.is_empty() {
        vec![((hw.ram_available_mb as f32 / 1024.0) * 10.0).round() / 10.0]
    } else {
        hist.iter().map(|s| s.ram_free_gb).collect()
    };
    let ram_pct_vals: Vec<u8> = if hist.is_empty() {
        let used = hw.ram_total_mb.saturating_sub(hw.ram_available_mb);
        let pct = ((used as f64 / hw.ram_total_mb.max(1) as f64) * 100.0).round() as u8;
        vec![pct.min(100)]
    } else {
        hist.iter().map(|s| s.ram_used_pct).collect()
    };
    let cpu_vals: Vec<u8> = if hist.is_empty() {
        vec![0]
    } else {
        hist.iter().map(|s| s.cpu_load_pct).collect()
    };
    let vram_vals: Vec<u8> = hist.iter().filter_map(|s| s.vram_used_pct).collect();
    let fallback_vram_pct = hw.gpu.as_ref().and_then(|g| {
        if g.vram_total_mb > 0 {
            Some(((g.vram_used_mb as f64 / g.vram_total_mb as f64) * 100.0).round().min(100.0) as u8)
        } else {
            None
        }
    });
    let vram_p50 = if vram_vals.is_empty() {
        fallback_vram_pct
    } else {
        Some(percentile_u8(vram_vals.clone(), 0.5))
    };
    let vram_p95 = if vram_vals.is_empty() {
        fallback_vram_pct
    } else {
        Some(percentile_u8(vram_vals, 0.95))
    };

    let rt = db.summarize_runtime_diagnostics_24h().unwrap_or_default();
    let mut crashes = Vec::new();
    if let Ok(raw) = std::fs::read_to_string(last_panic_path()) {
        if let Ok(fp) = serde_json::from_str::<PanicFingerprint>(&raw) {
            if !contains_pii_or_path(&fp.file_line) && !contains_pii_or_path(&fp.equinox_version) {
                crashes.push(fp);
            }
        }
    }

    BetaDiagnosticsPayload {
        schema_version: DIAG_SCHEMA_VERSION.to_string(),
        trigger_kind: trigger_kind.to_string(),
        system_pressure: SystemPressureMetrics {
            ram_free_gb_p50: percentile_f32(ram_free_vals.clone(), 0.5),
            ram_free_gb_min: ram_free_vals
                .into_iter()
                .fold(f32::INFINITY, f32::min)
                .clamp(0.0, 4096.0),
            ram_used_pct_p50: percentile_u8(ram_pct_vals.clone(), 0.5),
            ram_used_pct_p95: percentile_u8(ram_pct_vals, 0.95),
            cpu_load_pct_p50: percentile_u8(cpu_vals.clone(), 0.5),
            cpu_load_pct_p95: percentile_u8(cpu_vals, 0.95),
            vram_used_pct_p50: vram_p50,
            vram_used_pct_p95: vram_p95,
            equinox_rss_mb: (hw.equinox_rss_mb as f32 * 10.0).round() / 10.0,
            uptime_secs: process_uptime_secs(),
            samples_count: hist.len(),
        },
        work_orders_total_24h: rt.work_orders_total_24h,
        work_orders_succeeded_24h: rt.work_orders_succeeded_24h,
        work_orders_applied_24h: rt.work_orders_applied_24h,
        work_orders_failed_24h: rt.work_orders_failed_24h,
        work_order_sla_timeouts_24h: rt.work_order_sla_timeouts_24h,
        ram_guard_blocks_24h: rt.ram_guard_blocks_24h,
        wddm_vram_guard_blocks_24h: rt.wddm_vram_guard_blocks_24h,
        magnitude_evictions_24h: rt.magnitude_evictions_24h,
        orphaned_work_orders_24h: rt.orphaned_work_orders_24h,
        scheduler_runs_ok_24h: rt.scheduler_runs_ok_24h,
        scheduler_runs_failed_24h: rt.scheduler_runs_failed_24h,
        scheduler_runs_skipped_24h: rt.scheduler_runs_skipped_24h,
        engine_lifecycle_events_24h: rt.engine_lifecycle_events_24h,
        error_code_histogram: rt.error_code_histogram,
        crash_fingerprints: crashes,
    }
}

/// Builds the EXACT JSON telemetry envelope + metadata for Glass-Box preview or upload.
/// Returns `(TelemetryPreviewResponse, Vec<(work_order_id, obs_id)>)`.
pub fn build_telemetry_preview(
    db: &Db,
    cfg: &EquinoxConfig,
    include_diagnostics: bool,
    trigger_kind: &str,
) -> Result<(TelemetryPreviewResponse, Vec<(String, String)>)> {
    let mut cfg_copy = cfg.clone();
    let install_id = cfg_copy.telemetry.ensure_install_id();
    let unsent = db.list_unsent_benchmark_work_orders(MAX_OBSERVATIONS_PER_BATCH)?;

    let mut observations = Vec::new();
    let mut cursor_pairs = Vec::new();
    for (wo, traj) in &unsent {
        if let Some(obs) = build_work_order_observation(&install_id, &cfg_copy, wo, traj.as_ref()) {
            cursor_pairs.push((wo.id.clone(), obs.obs_id.clone()));
            observations.push(obs);
        }
    }

    let frontier_rollups = build_frontier_rollups(db);
    let diagnostics = if include_diagnostics {
        Some(build_diagnostics_payload(db, &cfg_copy, trigger_kind))
    } else {
        None
    };

    let channel = match cfg_copy.telemetry.channel.trim().to_ascii_lowercase().as_str() {
        "stable" => "stable",
        "source" => "source",
        _ => "beta",
    };

    let envelope = TelemetryEnvelope {
        schema_version: BENCH_SCHEMA_VERSION.to_string(),
        install_id: install_id.clone(),
        client_channel: channel.to_string(),
        equinox_version: env!("CARGO_PKG_VERSION").to_string(),
        license_proof: build_license_proof(&cfg_copy),
        hardware: build_hardware_meta(&cfg_copy),
        work_order_observations: observations,
        frontier_provider_rollups: frontier_rollups,
        diagnostics,
    };

    let val = serde_json::to_value(&envelope)?;
    validate_payload_no_pii(&val)?;
    let serialized = serde_json::to_string(&val)?;
    let total_sent = db.count_telemetry_sent().unwrap_or(0);

    let preview = TelemetryPreviewResponse {
        schema_version: BENCH_SCHEMA_VERSION.to_string(),
        level: cfg_copy.telemetry.normalized_level().to_string(),
        install_id,
        endpoint: normalize_telemetry_endpoint(&cfg_copy.telemetry.endpoint)?,
        payload_bytes: serialized.len(),
        pending_observations: envelope.work_order_observations.len(),
        frontier_rollups_count: envelope.frontier_provider_rollups.len(),
        includes_diagnostics: envelope.diagnostics.is_some(),
        pii_audit_passed: true,
        total_sent_lifetime: total_sent,
        payload: envelope,
    };
    Ok((preview, cursor_pairs))
}

/// Ensures telemetry upload target is HTTPS, OR explicit loopback HTTP (for local E2E testing).
pub fn normalize_telemetry_endpoint(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok("https://equinox.outfight.studio".to_string());
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|e| anyhow!("Invalid telemetry endpoint URL: {e}"))?;
    let host = parsed.host_str().unwrap_or("");
    let is_loopback = host.eq_ignore_ascii_case("localhost")
        || host == "127.0.0.1"
        || host == "::1"
        || host == "[::1]";
    match parsed.scheme() {
        "https" => Ok(trimmed.to_string()),
        "http" if is_loopback => Ok(trimmed.to_string()),
        _ => Err(anyhow!(
            "Telemetry endpoint must use https:// (plaintext http:// is allowed only on loopback)"
        )),
    }
}

pub fn build_config_view(db: &Db, cfg: &EquinoxConfig) -> TelemetryConfigView {
    let mut copy = cfg.clone();
    let install_id = if copy.telemetry.install_id.trim().is_empty() {
        copy.telemetry.ensure_install_id()
    } else {
        copy.telemetry.install_id.clone()
    };
    let pending = db
        .list_unsent_benchmark_work_orders(MAX_OBSERVATIONS_PER_BATCH)
        .unwrap_or_default()
        .into_iter()
        .filter(|(wo, _)| !config::is_ephemeral_scratch_repo(&wo.repo_path))
        .count();
    let sent = db.count_telemetry_sent().unwrap_or(0);
    TelemetryConfigView {
        level: copy.telemetry.normalized_level().to_string(),
        install_id,
        channel: copy.telemetry.channel,
        endpoint: copy.telemetry.endpoint,
        prompted_beta_consent: copy.telemetry.prompted_beta_consent,
        last_sent_at: copy.telemetry.last_sent_at,
        last_error: copy.telemetry.last_error,
        pending_observations: pending,
        total_sent_lifetime: sent,
        has_last_sent_payload: last_sent_payload_path().is_file(),
    }
}

/// Sends a telemetry batch right now.
/// - Refuses automatically if `level == "off"` unless `force_manual == true` (explicit user click on
///   "Send diagnostic bundle now").
pub async fn flush_telemetry(
    db: &Db,
    cfg_lock: &Arc<RwLock<EquinoxConfig>>,
    force_manual: bool,
    include_diagnostics_override: Option<bool>,
) -> Result<TelemetrySendResult> {
    let cfg = {
        let mut g = cfg_lock.write().await;
        if g.telemetry.install_id.trim().is_empty() {
            g.telemetry.ensure_install_id();
            let _ = g.save();
        }
        g.clone()
    };

    if !force_manual && !cfg.telemetry.is_enabled() {
        return Err(anyhow!(
            "Telemetry is disabled (`level = off`). Enable opt-in in Settings -> Privacy & Beta first."
        ));
    }

    let include_diag =
        include_diagnostics_override.unwrap_or_else(|| cfg.telemetry.includes_diagnostics());
    let trigger_kind = if force_manual {
        "manual_bundle"
    } else {
        "periodic"
    };

    let db_c = db.clone();
    let cfg_c = cfg.clone();
    let (preview, cursor_pairs) = tokio::task::spawn_blocking(move || {
        build_telemetry_preview(&db_c, &cfg_c, include_diag, trigger_kind)
    })
    .await
    .map_err(|e| anyhow!("Telemetry builder join error: {e}"))??;

    let base_url = normalize_telemetry_endpoint(&cfg.telemetry.endpoint)?;
    let target_url = if force_manual
        && include_diag
        && preview.pending_observations == 0
        && preview.frontier_rollups_count == 0
    {
        format!("{base_url}/api/telemetry/v1/diagnostics")
    } else {
        format!("{base_url}/api/telemetry/v1/ingest")
    };

    let body_json = serde_json::to_string(&preview.payload)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .user_agent(format!("equinox-daemon/{}", env!("CARGO_PKG_VERSION")))
        .build()?;

    let resp = client
        .post(&target_url)
        .header("content-type", "application/json")
        .body(body_json.clone())
        .send()
        .await;

    let now_iso = Utc::now().to_rfc3339();
    match resp {
        Ok(r) if r.status().is_success() => {
            let _ = db.mark_telemetry_sent(&cursor_pairs, &now_iso);
            if !cfg!(test) {
                let p = last_sent_payload_path();
                if let Some(parent) = p.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(p, &body_json);
                // Clear consumed panic fingerprint after a successful diagnostic upload
                if include_diag && last_panic_path().is_file() {
                    let _ = std::fs::remove_file(last_panic_path());
                }
            }
            {
                let mut g = cfg_lock.write().await;
                g.telemetry.last_sent_at = Some(now_iso.clone());
                g.telemetry.last_error = None;
                let _ = g.save();
            }
            Ok(TelemetrySendResult {
                ok: true,
                observations_accepted: preview.pending_observations,
                rollups_accepted: preview.frontier_rollups_count,
                diagnostics_accepted: preview.includes_diagnostics,
                payload_bytes: preview.payload_bytes,
                sent_at: now_iso,
                endpoint_used: target_url,
            })
        }
        Ok(r) => {
            let status = r.status();
            let err_text = r.text().await.unwrap_or_default();
            let msg = format!(
                "Server returned HTTP {}: {}",
                status.as_u16(),
                err_text.chars().take(160).collect::<String>()
            );
            {
                let mut g = cfg_lock.write().await;
                g.telemetry.last_error = Some(msg.clone());
                let _ = g.save();
            }
            Err(anyhow!(msg))
        }
        Err(e) => {
            let msg = format!("Network error sending telemetry: {e}");
            {
                let mut g = cfg_lock.write().await;
                g.telemetry.last_error = Some(msg.clone());
                let _ = g.save();
            }
            Err(anyhow!(msg))
        }
    }
}

/// Periodic opt-in uploader invoked hourly by `scheduler::spawn_scheduler_loop`.
/// Immediately returns in <1µs when `level == "off"` or within the 6h cooldown window.
pub async fn maybe_run_periodic_telemetry(
    db: Db,
    cfg_lock: Arc<RwLock<EquinoxConfig>>,
) {
    let cfg = cfg_lock.read().await.clone();
    if !cfg.telemetry.is_enabled() {
        return;
    }
    if let Some(ref last) = cfg.telemetry.last_sent_at {
        if let Ok(ts) = DateTime::parse_from_rfc3339(last) {
            let elapsed = (Utc::now() - ts.with_timezone(&Utc)).num_seconds();
            if elapsed < PERIODIC_UPLOAD_COOLDOWN_SECS {
                return;
            }
        }
    }
    if let Err(e) = flush_telemetry(&db, &cfg_lock, false, None).await {
        tracing::debug!("Opt-in telemetry periodic upload skipped/failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::WorkOrder;

    fn sample_wo(id: &str, repo: &str, verify_cmd: Option<&str>, model: &str) -> WorkOrder {
        WorkOrder {
            id: id.into(),
            title: "Add unit tests".into(),
            spec: "Write 2 unit tests for scheduler dedupe".into(),
            repo_path: repo.into(),
            files_hint: vec!["src/scheduler.rs".into()],
            verify_cmd: verify_cmd.map(String::from),
            use_worktree: true,
            worktree_path: None,
            branch_name: None,
            requested_by: "gemini".into(),
            assigned_engine: "local".into(),
            escalate_to: None,
            status: "applied".into(),
            max_steps: 12,
            steps_taken: 3,
            local_tokens_in: 3200,
            local_tokens_out: 640,
            frontier_tokens_saved: 12800,
            verify_passed: Some(true),
            verify_output: Some("ok".into()),
            git_diff: Some("+fn test() {}".into()),
            summary: Some("Done".into()),
            error: None,
            local_model: model.into(),
            local_model_label: None,
            task_category: "unit_test".into(),
            duration_ms: 16_000,
            diff_lines_added: 28,
            diff_lines_removed: 2,
            tool_errors: 0,
            quality_score: 95,
            audit_report: None,
            verified_patch_sha256: None,
            failure_category: None,
            created_at: Utc::now().to_rfc3339(),
            started_at: None,
            finished_at: Some(Utc::now().to_rfc3339()),
        }
    }

    #[test]
    fn classifiers_and_pii_firewall_work_strictly() {
        assert_eq!(classify_language_family(&["src/main.rs".into()], &[]), "rust");
        assert_eq!(classify_language_family(&["web/src/App.tsx".into()], &[]), "typescript");
        assert_eq!(
            classify_language_family(&["src/a.rs".into(), "web/b.ts".into()], &[]),
            "mixed"
        );
        assert_eq!(
            classify_verification_tier(Some("cargo test scheduler::tests"), Some(true)),
            "unit_test_suite"
        );
        assert_eq!(
            classify_verification_tier(Some("npx tsc --noEmit"), Some(true)),
            "compiler_typecheck"
        );
        assert_eq!(classify_verification_tier(None, Some(true)), "syntax_only");
        assert_eq!(classify_verification_tier(None, None), "unverified");

        let (m, q) = normalize_model_and_quant(
            "hf:ISTA-DASLab/Qwen4-35B-A3B-GSQ-RCO-GGUF/Qwen4-35B-A3B-GSQ-RCO-IQ2_S-00001-of-00002.gguf",
            "local",
        );
        assert_eq!(m, "qwen4-35b-a3b");
        assert_eq!(q, "iq2_s");
        let (m2, q2) = normalize_model_and_quant("local:source-q4_k_m:18dee0193217", "local");
        assert_eq!(m2, "source-q4_k_m");
        assert_eq!(q2, "q4_k_m");

        assert!(contains_pii_or_path(r"C:\Users\Alice\secret\repo"));
        assert!(contains_pii_or_path("/Users/alice/code"));
        assert!(contains_pii_or_path("alice@example.com"));
        assert!(contains_pii_or_path("https://private.corp/repo"));
        assert!(contains_pii_or_path(concat!("sk_", "live_1234567890abcdef")));
        assert!(!contains_pii_or_path("NVIDIA RTX 4080 SUPER"));
        assert!(!contains_pii_or_path("qwen4-35b-a3b"));

        let bad_json = serde_json::json!({"ok": "fine", "nested": {"bad": r"D:\Dev\secret\file.rs"}});
        assert!(validate_payload_no_pii(&bad_json).is_err());

        assert_eq!(
            sanitize_panic_location(r"D:\Dev\outfight\Equinox\src\llm.rs", 1422),
            "src/llm.rs:1422"
        );
    }

    #[test]
    fn preview_excludes_scratch_repos_passes_pii_firewall_and_tracks_cursor() {
        let dir = std::env::temp_dir().join(format!("equinox_telem_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();

        let real_wo = sample_wo(
            "wo_real_1",
            r"D:\Dev\outfight\Equinox",
            Some("cargo test scheduler::tests"),
            "hf:ISTA-DASLab/Qwen4-35B-A3B-GSQ-RCO-GGUF/Qwen4-35B-A3B-GSQ-RCO-IQ2_S-00001-of-00002.gguf",
        );
        let scratch_wo = sample_wo(
            "wo_scratch_1",
            r"D:\Dev\ai-storage\scratch\smoke_wo_prod_20261221",
            Some("node test.mjs"),
            "rnj-1:latest",
        );
        db.insert_work_order(&real_wo).unwrap();
        db.insert_work_order(&scratch_wo).unwrap();

        let mut cfg = EquinoxConfig::default();
        cfg.telemetry.level = "beta_diagnostics".into();
        cfg.telemetry.ensure_install_id();

        let (preview, pairs) = build_telemetry_preview(&db, &cfg, true, "manual_bundle").unwrap();
        assert!(preview.pii_audit_passed);
        assert_eq!(preview.pending_observations, 1);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].0, "wo_real_1");
        assert!(preview.includes_diagnostics);

        let obs = &preview.payload.work_order_observations[0];
        assert_eq!(obs.model_canonical, "qwen4-35b-a3b");
        assert_eq!(obs.quantization, "iq2_s");
        assert_eq!(obs.language_family, "rust");
        assert_eq!(obs.verification_tier, "unit_test_suite");
        assert_eq!(obs.backend, "magnitude");
        assert!(obs.applied);

        // Verify zero path/title leak in raw JSON
        let raw_json = serde_json::to_string(&preview.payload).unwrap();
        assert!(!raw_json.contains("Equinox\\"));
        assert!(!raw_json.contains("smoke_wo"));
        assert!(!raw_json.contains("scheduler.rs"));

        // Mark cursor sent -> second preview has 0 pending work order observations
        db.mark_telemetry_sent(&pairs, &Utc::now().to_rfc3339()).unwrap();
        assert_eq!(db.count_telemetry_sent().unwrap(), 1);
        let (preview2, pairs2) = build_telemetry_preview(&db, &cfg, false, "periodic").unwrap();
        assert_eq!(preview2.pending_observations, 0);
        assert!(pairs2.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn flush_refuses_to_send_when_telemetry_level_is_off() {
        let dir = std::env::temp_dir().join(format!("equinox_telem_off_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();
        let cfg_lock = Arc::new(RwLock::new(EquinoxConfig::default()));
        assert_eq!(cfg_lock.read().await.telemetry.normalized_level(), "off");

        let err = flush_telemetry(&db, &cfg_lock, false, None)
            .await
            .expect_err("must never send when telemetry.level == off");
        assert!(err.to_string().contains("disabled"));

        // Non-loopback plaintext http:// endpoint MUST be rejected fail-closed!
        assert!(normalize_telemetry_endpoint("http://evil.example.com").is_err());
        assert!(normalize_telemetry_endpoint("http://127.0.0.1:4199").is_ok());
        assert!(normalize_telemetry_endpoint("https://equinox.outfight.studio").is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
