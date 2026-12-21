use crate::brain;
use crate::catalog;
use crate::config::{self, EquinoxConfig};
use crate::db::{ArenaTaskRow, Db};
use crate::llm::LocalEngineManager;
use crate::providers;
use crate::setup;
use anyhow::{Result, anyhow};
use chrono::Utc;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use uuid::Uuid;
use walkdir::WalkDir;

static ARENA_RUNNING: AtomicBool = AtomicBool::new(false);
/// C11-L03 + C12-L03: Per-run isolated cancellation token (`Arc<AtomicBool>`) owned by each run.
/// A delayed cancellation handle targeting Run 1 mutates ONLY Run 1's dedicated `Arc<AtomicBool>`
/// and can NEVER overwrite or clear Run 2's cancellation token, while availability (`ARENA_RUNNING`)
/// is released ONLY AFTER full teardown completes!
fn active_cancel_slot() -> &'static Mutex<Option<Arc<AtomicBool>>> {
    static SLOT: OnceLock<Mutex<Option<Arc<AtomicBool>>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ArenaProgressState {
    pub running: bool,
    pub run_id: Option<String>,
    pub suite: String,
    pub current_model: Option<String>,
    pub current_task_title: Option<String>,
    pub completed_steps: usize,
    pub total_steps: usize,
    pub percent: u8,
    pub status_pt: String,
    #[serde(default)]
    pub status_en: String,
    pub last_tps: Option<f32>,
}

fn live_progress() -> &'static Mutex<ArenaProgressState> {
    static P: OnceLock<Mutex<ArenaProgressState>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(ArenaProgressState::default()))
}

pub fn get_progress() -> ArenaProgressState {
    live_progress()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

pub fn request_cancel() -> bool {
    let token = active_cancel_slot().lock().ok().and_then(|g| g.clone());
    if let Some(tok) = token {
        tok.store(true, Ordering::SeqCst);
        true
    } else {
        false
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArenaCheckResult {
    pub label: String,
    pub passed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArenaTaskOutcome {
    pub task_id: String,
    pub task_title: String,
    pub category: String,
    pub weight: u8,
    pub quality_score: u8,
    pub speed_score: u8,
    pub total_score: u8,
    pub passed_checks: usize,
    pub total_checks: usize,
    pub checks: Vec<ArenaCheckResult>,
    pub duration_ms: u64,
    pub tokens_per_sec: f32,
    pub output_tokens: u64,
    pub output_preview: String,
    pub error: Option<String>,
    /// Unified 4-Pillar Rubric (50% correctness, 25% compliance, 15% resilience, 10% efficiency)
    #[serde(default)]
    pub correctness_score: u8,
    #[serde(default)]
    pub compliance_score: u8,
    #[serde(default)]
    pub resilience_score: u8,
    #[serde(default)]
    pub efficiency_score: u8,
    /// Strict pass@1 gate (correctness >= 80 && compliance >= 70)
    #[serde(default)]
    pub strict_passed: bool,
    /// Verification engine: "aider_patch+node_exec" | "node_exec" | "bfcl_schema" | "mutation_test" | "ifeval_strict" | "static_rubric"
    #[serde(default)]
    pub verified_by: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArenaSystemContext {
    pub captured_at: String,
    pub gpu_util_pct: Option<u8>,
    pub vram_used_gb: Option<f32>,
    pub vram_total_gb: Option<f32>,
    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
    pub ram_used_pct: u8,
    pub cpu_load_pct: u8,
    pub active_ai_sessions: usize,
    /// "calm" | "moderate" | "heavy"
    pub load_level: String,
    pub label_pt: String,
    #[serde(default)]
    pub label_en: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArenaModelResult {
    pub model: String,
    pub rank: usize,
    pub overall_score: f32,
    pub quality_avg: f32,
    pub speed_avg_tps: f32,
    pub avg_latency_secs: f32,
    pub checks_passed: usize,
    pub checks_total: usize,
    pub pass_rate_pct: f32,
    #[serde(default)]
    pub tasks: Vec<ArenaTaskOutcome>,
    #[serde(default)]
    pub system_context: Option<ArenaSystemContext>,
    #[serde(default)]
    pub tested_at: Option<String>,
    #[serde(default)]
    pub reused_from_run_id: Option<String>,
    /// Unified 4-pillar weighted averages + strict pass@1 count
    #[serde(default)]
    pub correctness_avg: f32,
    #[serde(default)]
    pub compliance_avg: f32,
    #[serde(default)]
    pub resilience_avg: f32,
    #[serde(default)]
    pub efficiency_avg: f32,
    #[serde(default)]
    pub strict_pass_count: usize,
    #[serde(default)]
    pub strict_pass_rate_pct: f32,
    /// "local" | "claude" | "codex" | "gemini"
    #[serde(default = "default_provider_local")]
    pub provider_kind: String,
    #[serde(default)]
    pub resolved_model: Option<String>,
    #[serde(default)]
    pub total_input_tokens: u64,
    #[serde(default)]
    pub total_output_tokens: u64,
    #[serde(default)]
    pub est_cost_usd: f64,
    /// F-M04: Canonical native Ollama API base that produced this local model result (None for cloud/legacy default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_base: Option<String>,
    /// C11-M10: True when this local result was reused from a legacy record whose original
    /// execution endpoint was never recorded — prevents reuse from fabricating provenance and
    /// ensures winner activation still prompts for explicit server confirmation!
    #[serde(default, skip_serializing_if = "is_false")]
    pub origin_inferred_legacy: bool,
    /// C15-M04: True when legacy persisted JSON omitted the `tasks` key entirely (distinct from
    /// explicit `"tasks": []`), preserved across re-serialization & wire transport!
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub legacy_tasks_omitted: bool,
}

/// C15-M04: Deserializes an Arena run JSON payload while preserving whether any competitor
/// genuinely omitted the `tasks` field (so re-judging or wire transport never silently converts
/// absent legacy metadata into explicit `"tasks": []`).
pub fn deserialize_arena_run(payload: &str) -> Result<ArenaRunResult> {
    let raw: Value = serde_json::from_str(payload)?;
    let mut run: ArenaRunResult = serde_json::from_value(raw.clone())?;
    if let Some(arr) = raw.get("results").and_then(|v| v.as_array()) {
        for (i, mr) in run.results.iter_mut().enumerate() {
            if let Some(obj) = arr.get(i).and_then(|v| v.as_object()) {
                if !obj.contains_key("tasks") {
                    mr.legacy_tasks_omitted = true;
                }
            }
        }
    }
    Ok(run)
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// C11-M08: Canonical typed target identifier matching frontend `arenaModelHistoryKey` byte-for-byte
/// (`cloud:<provider>:<model>`, `local:<endpoint/v1>:<model>`, or `local:legacy-unknown:<model>`)
/// so local and cloud competitors with identical names NEVER collide in votes, judging, or recommendations!
pub fn arena_model_result_key(mr: &ArenaModelResult, run_ollama_base: Option<&str>) -> String {
    let model = mr.model.trim();
    let pkind = mr.provider_kind.trim().to_ascii_lowercase();
    if !pkind.is_empty() && pkind != "local" {
        return format!("cloud:{pkind}:{model}");
    }
    if mr.origin_inferred_legacy {
        return format!("local:legacy-unknown:{model}");
    }
    let resolved_base = mr
        .endpoint_base
        .as_deref()
        .or(run_ollama_base)
        .and_then(|b| {
            let trimmed = b.trim().trim_end_matches('/');
            if trimmed.is_empty() {
                None
            } else {
                Some(
                    config::LocalEngineConfig::canonicalize_native_ollama_base(trimmed)
                        .unwrap_or_else(|| trimmed.to_string()),
                )
            }
        });
    match resolved_base {
        Some(base) => format!("local:{base}/v1:{model}"),
        None => format!("local:legacy-unknown:{model}"),
    }
}

/// C12-M08 + C13-M06: Parses a canonical typed Arena target key into `(endpoint, model)`
/// while preserving URL path case for `local:<endpoint>:<model>` — uses `rfind("/v1:")` so gateway
/// paths containing embedded `/v1:` tokens are NOT split prematurely!
fn split_local_typed_key(rest: &str) -> Option<(&str, &str)> {
    let lower = rest.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        if let Some(idx) = lower.rfind("/v1:") {
            return Some((&rest[..idx + 3], &rest[idx + 4..]));
        }
        let after_scheme = rest.find("://")? + 3;
        let path_start = rest[after_scheme..]
            .find('/')
            .map(|i| after_scheme + i)
            .unwrap_or(rest.len());
        let search_from = if path_start < rest.len() {
            path_start
        } else {
            after_scheme
        };
        let sep = rest[search_from..].rfind(':')? + search_from;
        return Some((&rest[..sep], &rest[sep + 1..]));
    }
    None
}

/// C13-M06: Structured candidate-aware matcher comparing a raw typed Arena key against a concrete
/// `ArenaModelResult`'s recorded `(provider_kind, endpoint_base, model)` tuple. Strips `local:`
/// from the left and `:<model>` from the right so ANY embedded `/v1:` inside a gateway path is
/// compared strictly case-sensitively!
pub fn arena_typed_key_matches_result(
    raw_key: &str,
    mr: &ArenaModelResult,
    run_ollama_base: Option<&str>,
) -> bool {
    let trimmed = raw_key.trim();
    if trimmed.is_empty() {
        return false;
    }
    let model = mr.model.trim();
    let pkind = mr.provider_kind.trim().to_ascii_lowercase();
    if !pkind.is_empty() && pkind != "local" {
        return trimmed.eq_ignore_ascii_case(&format!("cloud:{pkind}:{model}"));
    }
    let resolved_base = if mr.origin_inferred_legacy {
        None
    } else {
        mr.endpoint_base
            .as_deref()
            .or(run_ollama_base)
            .and_then(|b| {
                let t = b.trim().trim_end_matches('/');
                if t.is_empty() {
                    None
                } else {
                    Some(
                        config::LocalEngineConfig::canonicalize_native_ollama_base(t)
                            .unwrap_or_else(|| t.to_string()),
                    )
                }
            })
    };
    let Some(base) = resolved_base else {
        return trimmed.eq_ignore_ascii_case(&format!("local:legacy-unknown:{model}"));
    };
    if !trimmed.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("local:")) {
        return false;
    }
    let Some(rest) = trimmed.get(6..) else {
        return false;
    };
    let suffix_len = model.len() + 1;
    if rest.len() <= suffix_len {
        return false;
    }
    let split_pos = rest.len() - suffix_len;
    if !rest.is_char_boundary(split_pos) || rest.as_bytes()[split_pos] != b':' {
        return false;
    }
    if !rest[split_pos + 1..].eq_ignore_ascii_case(model) {
        return false;
    }
    let ep_slice = &rest[..split_pos];
    let expected_ep = format!("{base}/v1");
    config::LocalEngineConfig::endpoints_equal(ep_slice, &expected_ep)
}

/// C13-M11: True when every recorded task outcome on `mr` failed due to execution or GPU
/// coordination error (disqualified from Arena winner selection & profile evidence scoring).
pub fn is_arena_result_all_errors(mr: &ArenaModelResult) -> bool {
    !mr.tasks.is_empty()
        && mr
            .tasks
            .iter()
            .all(|t| t.error.is_some() || t.verified_by.trim().eq_ignore_ascii_case("error"))
}

/// C12-M08: Compares two canonical typed Arena target keys while preserving case-sensitive URL
/// path prefixes (`/Team/v1` != `/team/v1`), treating scheme/host/provider/model case-insensitively!
#[allow(dead_code)]
pub fn arena_typed_keys_equal(a: &str, b: &str) -> bool {
    let ta = a.trim();
    let tb = b.trim();
    if ta.is_empty() || tb.is_empty() {
        return false;
    }
    let la = ta.to_ascii_lowercase();
    let lb = tb.to_ascii_lowercase();
    if la.starts_with("local:") && lb.starts_with("local:") {
        let ra = &ta[6..];
        let rb = &tb[6..];
        let rla = &la[6..];
        let rlb = &lb[6..];
        if rla.starts_with("legacy-unknown:") || rlb.starts_with("legacy-unknown:") {
            return rla == rlb;
        }
        if let (Some((ep_a, m_a)), Some((ep_b, m_b))) =
            (split_local_typed_key(ra), split_local_typed_key(rb))
        {
            return config::LocalEngineConfig::endpoints_equal(ep_a, ep_b)
                && m_a.trim().eq_ignore_ascii_case(m_b.trim());
        }
        return ra == rb;
    }
    if la.starts_with("cloud:") && lb.starts_with("cloud:") {
        return la == lb;
    }
    ta == tb
}

/// C11-M08 + C12-M08 + C13-M06: Resolves an incoming target key (either canonical typed key or
/// unambiguous legacy bare model name) against `run.results` using structured candidate matching!
fn resolve_arena_result_key_for_run(run: &ArenaRunResult, raw_key: &str) -> Result<String> {
    let trimmed = raw_key.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("Identificador de alvo Arena vazio."));
    }
    let typed_pairs: Vec<(String, &ArenaModelResult)> = run
        .results
        .iter()
        .map(|mr| (arena_model_result_key(mr, run.ollama_base.as_deref()), mr))
        .collect();
    if let Some((exact_key, _)) = typed_pairs
        .iter()
        .find(|(_, mr)| arena_typed_key_matches_result(trimmed, mr, run.ollama_base.as_deref()))
    {
        return Ok(exact_key.clone());
    }
    let lower_trimmed = trimmed.to_ascii_lowercase();
    if lower_trimmed.starts_with("local:") || lower_trimmed.starts_with("cloud:") {
        return Err(anyhow!(
            "Alvo tipado `{trimmed}` não corresponde a nenhum competidor desta execução Arena."
        ));
    }
    let bare_matches: Vec<&String> = typed_pairs
        .iter()
        .filter(|(_, mr)| mr.model.eq_ignore_ascii_case(trimmed))
        .map(|(tk, _)| tk)
        .collect();
    match bare_matches.len() {
        1 => Ok(bare_matches[0].clone()),
        n if n > 1 => Err(anyhow!(
            "Alvo Arena ambíguo `{trimmed}` ({n} competidores compartilham este nome). Informe o identificador tipado completo."
        )),
        _ => Err(anyhow!(
            "Modelo `{trimmed}` não encontrado nesta execução Arena."
        )),
    }
}

fn default_provider_local() -> String {
    "local".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArenaJudgeVerdict {
    pub judge_provider: String,
    pub judged_at: String,
    pub summary_pt: String,
    pub model_scores: HashMap<String, f32>,
    pub model_notes: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArenaRunResult {
    pub id: String,
    pub suite: String,
    pub suite_label_pt: String,
    #[serde(default)]
    pub suite_label_en: String,
    pub models_tested: Vec<String>,
    pub tasks_count: usize,
    pub winner_model: Option<String>,
    pub summary_pt: String,
    #[serde(default)]
    pub summary_en: String,
    pub duration_secs: f32,
    pub cancelled: bool,
    pub results: Vec<ArenaModelResult>,
    #[serde(default)]
    pub blind_votes: HashMap<String, String>,
    #[serde(default)]
    pub judge_verdict: Option<ArenaJudgeVerdict>,
    #[serde(default)]
    pub tasks_fingerprint: String,
    /// F-M04: Canonical native Ollama API base used for local models in this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ollama_base: Option<String>,
    #[serde(default)]
    pub system_context: Option<ArenaSystemContext>,
    #[serde(default)]
    pub fresh_models_count: usize,
    #[serde(default)]
    pub reused_models_count: usize,
    #[serde(default)]
    pub rubric_version: String,
    /// C13-M03: Strictly monotonic mutation counter incremented on every blind vote / judge update
    /// so clients reject older out-of-order responses instead of erasing newer votes or verdicts!
    #[serde(default)]
    pub mutation_revision: u64,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArenaSuiteInfo {
    pub id: String,
    pub label_pt: String,
    #[serde(default)]
    pub label_en: String,
    pub description_pt: String,
    #[serde(default)]
    pub description_en: String,
    pub task_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuggestedRival {
    pub id: String,
    pub name: String,
    pub size_gb: f32,
    pub fit_label: String,
    pub tier: String,
    pub tagline: String,
    /// F-H02: Canonical loopback Ollama endpoint bound to this Arena rival suggestion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_endpoint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetectedRepo {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArenaOverview {
    pub installed_models: Vec<String>,
    pub active_model: String,
    pub available_architects: Vec<String>,
    pub detected_repos: Vec<DetectedRepo>,
    pub suggested_rivals: Vec<SuggestedRival>,
    pub suites: Vec<ArenaSuiteInfo>,
    pub tasks: Vec<ArenaTaskRow>,
    pub progress: ArenaProgressState,
    pub runs: Vec<ArenaRunResult>,
    #[serde(default)]
    pub current_system_context: Option<ArenaSystemContext>,
    /// Maps each suite id -> installed models already tested on that suite's current enabled tasks
    #[serde(default)]
    pub tested_by_suite: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub node_runtime_available: bool,
    #[serde(default)]
    pub rubric_version: String,
    #[serde(default)]
    pub connected_cloud_models: Vec<providers::CloudBenchmarkTarget>,
    /// F-H02: Canonical loopback Ollama `/v1` endpoint used by Arena discovery & execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ollama_endpoint: Option<String>,
    /// C10-M06: Canonical endpoint of the currently active primary local model so Arena NEVER
    /// conflates same-name models across different endpoints (`/Team/v1` vs `/Other/v1`)!
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_model_endpoint: Option<String>,
    /// C10-H03: Collision-free typed tested markers (`"local:<model_lower>"` / `"cloud:<model_lower>"`).
    #[serde(default)]
    pub tested_targets_by_suite: HashMap<String, Vec<String>>,
}

/// C10-H03 + C10-M06: Explicit typed Arena target specification separating local Ollama models
/// (bound to a specific loopback endpoint) from explicit cloud subscription targets!
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ArenaTargetSpec {
    /// "local" | "cloud"
    pub kind: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ArenaResolvedTarget {
    Local { model: String, ollama_base: String },
    Cloud { model: String, provider: String },
}

impl ArenaResolvedTarget {
    pub(crate) fn model(&self) -> &str {
        match self {
            Self::Local { model, .. } | Self::Cloud { model, .. } => model,
        }
    }

    pub(crate) fn is_cloud(&self) -> bool {
        matches!(self, Self::Cloud { .. })
    }

    pub(crate) fn provider_kind(&self) -> &str {
        match self {
            Self::Local { .. } => "local",
            Self::Cloud { provider, .. } => provider,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct UpsertArenaTaskReq {
    pub id: Option<String>,
    pub suite: Option<String>,
    pub title: String,
    pub category: String,
    pub prompt: String,
    #[serde(default)]
    pub must_contain: Vec<String>,
    #[serde(default)]
    pub must_not_contain: Vec<String>,
    #[serde(default)]
    pub require_json: bool,
    pub max_words: Option<u32>,
    pub weight: Option<u8>,
    pub enabled: Option<bool>,
    pub curated_by: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StartArenaRunReq {
    pub suite: Option<String>,
    #[serde(default)]
    pub models: Vec<String>,
    /// C10-H03 + C10-M06: Preferred explicit typed targets carrying local vs cloud provenance & endpoint!
    #[serde(default)]
    pub targets: Vec<ArenaTargetSpec>,
    /// C10-M06: Optional expected Ollama `/v1` endpoint from Arena overview to block silent cross-gateway redirection!
    #[serde(default)]
    pub ollama_endpoint: Option<String>,
    #[serde(default)]
    pub task_ids: Vec<String>,
    /// Default true: skips models already tested on this exact suite/task set and merges them into the podium
    #[serde(default = "default_true")]
    pub skip_tested: bool,
    /// C18-H03: Auto-generated repo/replay personal tasks stay local-only unless explicitly approved!
    #[serde(default)]
    pub allow_external_personal_tasks: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProfileSuiteReq {
    /// "fullstack" | "backend" | "mobile" | "data" | "devops" | "product_writing"
    #[serde(default = "default_role")]
    pub role: String,
    /// "typescript" | "rust" | "python" | "go" | "php" | "java" | "csharp" | "flutter" | "swift" | "sql" | "general"
    #[serde(default = "default_stack")]
    pub stack: String,
    /// "pt" | "en"
    #[serde(default = "default_lang")]
    pub language: String,
    pub repo_path: Option<String>,
    #[serde(default = "default_true")]
    pub include_replay: bool,
}

fn default_role() -> String {
    "fullstack".to_string()
}
fn default_stack() -> String {
    "typescript".to_string()
}
fn default_lang() -> String {
    "pt".to_string()
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct CoDesignReq {
    /// "claude" | "codex" | "gemini" | "local"
    pub architect: String,
    pub repo_path: Option<String>,
    /// C15-H01: True when the user deliberately cleared the repository field (disables any fallback scan!).
    #[serde(default)]
    pub omit_repo: bool,
    pub focus_note: Option<String>,
    #[serde(default = "default_lang")]
    pub language: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoDna {
    pub repo_name: String,
    pub repo_path: String,
    pub languages: Vec<String>,
    pub frameworks: Vec<String>,
    pub recent_commits: Vec<String>,
    pub sample_snippets: Vec<(String, String)>,
}

/// Redacts API keys, tokens, PEMs, DB URLs, credentials, and emails using the single centralized
/// Equinox redaction boundary (`review::redact_secrets_in_diff`) plus email scrubbing.
pub fn redact_secrets(input: &str) -> String {
    static EMAIL_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let mut out = crate::review::redact_secrets_in_diff(input)
        .replace("[REDACTED_SECRET]", "[REDACTED]");
    if let Some(re) = EMAIL_RE
        .get_or_init(|| Regex::new(r"([a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,})").ok())
    {
        out = re.replace_all(&out, "[REDACTED]").into_owned();
    }
    out
}

/// Scans ANY local repository in <150ms across 12+ language ecosystems to extract real dependencies,
/// 3 real source snippets, and recent git commits.
pub fn scan_repo_dna(repo_path: &str) -> Option<RepoDna> {
    if repo_path.trim().is_empty() {
        return None;
    }
    let root = Path::new(repo_path);
    if !root.is_dir() {
        return None;
    }
    let repo_name = root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("repo")
        .to_string();

    let mut langs: Vec<String> = Vec::new();
    let mut frameworks: Vec<String> = Vec::new();
    let mut add_lang = |l: &str| {
        if !langs.iter().any(|x| x == l) {
            langs.push(l.to_string());
        }
    };
    let mut add_fw = |f: &str| {
        if !frameworks.iter().any(|x| x == f) {
            frameworks.push(f.to_string());
        }
    };

    // Inspect real manifests (root + common web/server subdirs)
    let probe_dirs = [root.to_path_buf(), root.join("web"), root.join("frontend"), root.join("backend"), root.join("app")];
    for d in &probe_dirs {
        if !d.is_dir() {
            continue;
        }
        if let Ok(txt) = std::fs::read_to_string(d.join("Cargo.toml")) {
            add_lang("Rust");
            let l = txt.to_ascii_lowercase();
            if l.contains("axum") { add_fw("Axum"); }
            if l.contains("tokio") { add_fw("Tokio"); }
            if l.contains("rusqlite") || l.contains("sqlx") { add_fw("SQLite/SQLx"); }
            if l.contains("tauri") { add_fw("Tauri"); }
        }
        if let Ok(txt) = std::fs::read_to_string(d.join("package.json")) {
            let l = txt.to_ascii_lowercase();
            if l.contains("typescript") || d.join("tsconfig.json").is_file() {
                add_lang("TypeScript");
            } else {
                add_lang("JavaScript");
            }
            if l.contains("\"react\"") { add_fw("React"); }
            if l.contains("\"next\"") { add_fw("Next.js"); }
            if l.contains("\"nuxt\"") { add_fw("Nuxt/Nitro"); }
            if l.contains("\"vue\"") { add_fw("Vue"); }
            if l.contains("\"vitest\"") { add_fw("Vitest"); }
            if l.contains("\"jest\"") { add_fw("Jest"); }
            if l.contains("\"express\"") || l.contains("\"fastify\"") { add_fw("Node API"); }
            if l.contains("\"prisma\"") || l.contains("\"drizzle\"") || l.contains("\"postgres\"") {
                add_fw("PostgreSQL");
            }
        }
        if let Ok(txt) = std::fs::read_to_string(d.join("pyproject.toml"))
            .or_else(|_| std::fs::read_to_string(d.join("requirements.txt")))
        {
            add_lang("Python");
            let l = txt.to_ascii_lowercase();
            if l.contains("fastapi") { add_fw("FastAPI"); }
            if l.contains("django") { add_fw("Django"); }
            if l.contains("pytest") { add_fw("Pytest"); }
            if l.contains("pandas") || l.contains("polars") { add_fw("Data/Pandas"); }
            if l.contains("torch") { add_fw("PyTorch"); }
        }
        if d.join("go.mod").is_file() {
            add_lang("Go");
            if let Ok(txt) = std::fs::read_to_string(d.join("go.mod")) {
                let l = txt.to_ascii_lowercase();
                if l.contains("gin-gonic") { add_fw("Gin"); }
                if l.contains("fiber") { add_fw("Fiber"); }
            }
        }
        if let Ok(txt) = std::fs::read_to_string(d.join("composer.json")) {
            add_lang("PHP");
            if txt.to_ascii_lowercase().contains("laravel") { add_fw("Laravel"); }
        }
        if d.join("pubspec.yaml").is_file() {
            add_lang("Dart");
            add_fw("Flutter");
        }
        if d.join("pom.xml").is_file() || d.join("build.gradle").is_file() || d.join("build.gradle.kts").is_file() {
            add_lang("Java/Kotlin");
            add_fw("Spring/JVM");
        }
        if d.join("Gemfile").is_file() {
            add_lang("Ruby");
            add_fw("Rails");
        }
        if d.join("Package.swift").is_file() {
            add_lang("Swift");
        }
        if d.join("Dockerfile").is_file() || d.join("docker-compose.yml").is_file() {
            add_fw("Docker");
        }
        if d.join("supabase").is_dir() {
            add_fw("Supabase/Postgres");
        }
    }

    // Grab up to 3 concise real source snippets (~35 lines each) from actual project files
    let code_exts = ["rs", "ts", "tsx", "js", "py", "go", "php", "dart", "java", "kt", "cs", "rb", "swift"];
    let mut sample_snippets: Vec<(String, String)> = Vec::new();
    let mut scanned = 0usize;
    for entry in WalkDir::new(root)
        .max_depth(4)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            let n = e.file_name().to_string_lossy();
            if n.starts_with('.') {
                return false;
            }
            !matches!(
                n.as_ref(),
                "node_modules" | "target" | "dist" | "build" | "vendor" | "__pycache__" | "Saved" | "Intermediate" | "coverage"
            )
        })
        .flatten()
    {
        if scanned >= 180 || sample_snippets.len() >= 3 {
            break;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        scanned += 1;
        let path = entry.path();
        let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
        if !code_exts.contains(&ext) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        if !(300..=64_000).contains(&meta.len()) {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(path) {
            let lines: Vec<&str> = raw.lines().take(36).collect();
            if lines.len() < 12 {
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned();
            let snippet = redact_secrets(&lines.join("\n"));
            if ext == "py" {
                add_lang("Python");
            } else if ext == "cs" {
                add_lang("C#/.NET");
            }
            sample_snippets.push((rel, snippet));
        }
    }

    // Last 6 git commits (best-effort, fast)
    let recent_commits = Command::new("git")
        .args(["-C", &root.to_string_lossy(), "log", "-n", "6", "--pretty=format:%s"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(|l| redact_secrets(l.trim()))
                .filter(|l| !l.is_empty())
                .take(6)
                .collect()
        })
        .unwrap_or_default();

    Some(RepoDna {
        repo_name,
        repo_path: root.to_string_lossy().into_owned(),
        languages: langs,
        frameworks,
        recent_commits,
        sample_snippets,
    })
}

/// Extracts real recent user prompts from Claude / Codex / Antigravity session transcripts
/// (scrubbing system prompt boilerplate, raw JSON, and secrets!).
pub fn extract_recent_user_prompts(limit: usize) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let Some(home) = dirs::home_dir() else {
        return out;
    };

    let push_clean = |provider: &str, raw: &str, out: &mut Vec<(String, String)>, seen: &mut HashSet<String>| {
        let trimmed = raw.trim();
        if trimmed.len() < 46 || trimmed.len() > 420 {
            return;
        }
        let low = trimmed.to_ascii_lowercase();
        let noisy = [
            "<system", "<user_request", "<context_summary", "<!-- equinox", "# agents",
            "you are ", "act as ", "jsonrpc", "http://127.0.0.1", "```", "traceback",
            "command exited", "tool_result", "session_handoff", "ja loguei", "já loguei",
        ];
        if noisy.iter().any(|n| low.contains(n)) {
            return;
        }
        let actionable = [
            "fix", "bug", "erro", "test", "criar", "create", "add", "adicion", "refator",
            "refactor", "implement", "migra", "sql", "api", "rota", "route", "component",
            "hook", "deploy", "build", "otimiz", "optimiz", "melhor", "audit", "review",
            "bench", "query", "schema", "cache", "corrig", "ajust", "tela", "ui", "ux",
            "funç", "func", "script", "doc", "resum", "plano", "plan",
        ];
        if !actionable.iter().any(|k| low.contains(k)) {
            return;
        }
        let clean = redact_secrets(trimmed)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let key: String = clean.chars().take(60).collect::<String>().to_ascii_lowercase();
        if seen.insert(key) {
            out.push((provider.to_string(), clean));
        }
    };

    // 1. Recent Antigravity transcripts (sorted by mtime, top 6 files)
    let gemini_root = home.join(".gemini").join("antigravity").join("brain");
    if gemini_root.is_dir() {
        let mut files: Vec<(std::time::SystemTime, std::path::PathBuf)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&gemini_root) {
            for e in rd.flatten() {
                let p = e.path().join(".system_generated").join("logs").join("transcript.jsonl");
                if let Ok(m) = std::fs::metadata(&p) {
                    if let Ok(mt) = m.modified() {
                        files.push((mt, p));
                    }
                }
            }
        }
        files.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, p) in files.into_iter().take(6) {
            if out.len() >= limit {
                break;
            }
            if let Ok(f) = File::open(&p) {
                for line in BufReader::new(f).lines().flatten().take(400) {
                    if !line.contains("\"USER\"") && !line.contains("USER_INPUT") {
                        continue;
                    }
                    if let Ok(v) = serde_json::from_str::<Value>(&line) {
                        if v.get("source").and_then(|s| s.as_str()) == Some("USER") {
                            if let Some(c) = v.get("content").and_then(|s| s.as_str()) {
                                push_clean("antigravity", c, &mut out, &mut seen);
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. Recent Claude sessions (top 6 jsonl files)
    let claude_root = home.join(".claude").join("projects");
    if claude_root.is_dir() && out.len() < limit {
        let mut files: Vec<(std::time::SystemTime, std::path::PathBuf)> = Vec::new();
        for e in WalkDir::new(&claude_root).max_depth(3).into_iter().flatten() {
            if e.file_type().is_file()
                && e.path().extension().and_then(|s| s.to_str()) == Some("jsonl")
            {
                if let Some(mt) = e.metadata().ok().and_then(|m| m.modified().ok()) {
                    files.push((mt, e.into_path()));
                }
            }
        }
        files.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, p) in files.into_iter().take(6) {
            if out.len() >= limit {
                break;
            }
            if let Ok(f) = File::open(&p) {
                for line in BufReader::new(f).lines().flatten().take(300) {
                    if !line.contains("\"type\":\"user\"") {
                        continue;
                    }
                    if let Ok(v) = serde_json::from_str::<Value>(&line) {
                        if let Some(c) = v.get("message").and_then(|m| m.get("content")).and_then(|s| s.as_str()) {
                            push_clean("claude", c, &mut out, &mut seen);
                        }
                    }
                }
            }
        }
    }

    out.truncate(limit);
    out
}

fn discover_active_repos(db: &Db) -> Vec<DetectedRepo> {
    let mut out: Vec<DetectedRepo> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut add = |raw: &str| {
        if raw.trim().is_empty() || !Path::new(raw).is_dir() {
            return;
        }
        let key = config::canonical_repo_key(raw);
        if key.is_empty() {
            return;
        }
        if seen.insert(key) {
            let name = Path::new(raw)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(raw)
                .to_string();
            out.push(DetectedRepo {
                name,
                path: raw.to_string(),
            });
        }
    };

    if let Ok(wos) = db.list_work_orders(40) {
        for w in wos {
            add(&w.repo_path);
        }
    }
    if let Ok(hfs) = db.list_session_handoffs(None, None, 20) {
        for h in hfs {
            add(&h.repo_path);
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        add(&cwd.to_string_lossy());
    }
    out.truncate(8);
    out
}

/// Seeds crisp, objective built-in benchmark tasks into SQLite on first visit (never overwrites user edits).
pub fn ensure_builtin_tasks(db: &Db) -> Result<()> {
    let existing = db.list_arena_tasks()?;
    let existing_ids: HashSet<String> = existing.into_iter().map(|t| t.id).collect();
    let now = Utc::now().to_rfc3339();

    let mut builtins: Vec<ArenaTaskRow> = crate::arena_verifier::build_harness_pro_tasks(&now);
    builtins.extend(vec![
        ArenaTaskRow {
            id: "bi_json_tool".into(),
            suite: "codigo_tools".into(),
            title: "JSON Tool-Call Estrito".into(),
            category: "tool_calling".into(),
            prompt: "Responda APENAS com um objeto JSON válido (sem markdown, sem crases, sem texto antes ou depois) contendo exatamente as chaves: \"action\" (valor \"patch_file\"), \"path\" (valor \"src/rates.ts\"), \"verify_cmd\" (valor \"npx vitest run\") e \"risk\" (valor \"low\").".into(),
            must_contain: vec!["patch_file".into(), "src/rates.ts".into(), "vitest".into()],
            must_not_contain: vec!["```".into(), "Thinking Process:".into()],
            require_json: true,
            max_words: Some(45),
            weight: 3,
            enabled: true,
            is_builtin: true,
            curated_by: "builtin".into(),
            local_only: false,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        ArenaTaskRow {
            id: "bi_ts_money_guard".into(),
            suite: "codigo_tools".into(),
            title: "Função TS Financeira (Centavos Seguros)".into(),
            category: "coding".into(),
            prompt: "Escreva em TypeScript uma função `export function toSafeCents(value: unknown): number` que converte um número ou string numérica para centavos inteiros usando `Number.isFinite` e `Math.round`, retornando `0` para `NaN`, `Infinity`, `null`, negativos ou inválidos. Responda só o código.".into(),
            must_contain: vec!["export function toSafeCents".into(), "Number.isFinite".into(), "Math.round".into()],
            must_not_contain: vec!["TODO".into(), "Thinking Process:".into()],
            require_json: false,
            max_words: Some(140),
            weight: 3,
            enabled: true,
            is_builtin: true,
            curated_by: "builtin".into(),
            local_only: false,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        ArenaTaskRow {
            id: "bi_vitest_unit".into(),
            suite: "codigo_tools".into(),
            title: "Teste Unitário Vitest sem Rede".into(),
            category: "testing".into(),
            prompt: "Escreva um teste unitário conciso em Vitest usando `describe`, `it`, `expect` e `vi.fn()` que prova que uma função `syncBooking(id, fetchFn)` não chama `fetchFn` quando `enabled === false` e retorna `{ localOnly: true }`. Responda só o código.".into(),
            must_contain: vec!["describe(".into(), "expect(".into(), "vi.fn".into(), "localOnly".into()],
            must_not_contain: vec!["it.skip".into(), "TODO".into()],
            require_json: false,
            max_words: Some(170),
            weight: 2,
            enabled: true,
            is_builtin: true,
            curated_by: "builtin".into(),
            local_only: false,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        ArenaTaskRow {
            id: "bi_sql_idempotent".into(),
            suite: "codigo_tools".into(),
            title: "Consulta SQL Segura (Postgres)".into(),
            category: "sql".into(),
            prompt: "Escreva uma única consulta SQL PostgreSQL somente leitura que soma `COALESCE(total_cents, 0)` agrupado por `status` na tabela `reservations` filtrando `property_id = $1` e `deleted_at IS NULL`. Responda apenas a query SQL.".into(),
            must_contain: vec!["SELECT".into(), "COALESCE".into(), "reservations".into(), "deleted_at IS NULL".into(), "GROUP BY".into()],
            must_not_contain: vec!["DROP".into(), "DELETE FROM".into()],
            require_json: false,
            max_words: Some(90),
            weight: 2,
            enabled: true,
            is_builtin: true,
            curated_by: "builtin".into(),
            local_only: false,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        ArenaTaskRow {
            id: "bi_pt_exec_diff".into(),
            suite: "codigo_tools".into(),
            title: "Resumo Executivo PT-BR (Modo Direto)".into(),
            category: "summary".into(),
            prompt: "Resuma este diff em português do Brasil em EXATAMENTE 3 bullets curtos (máximo 55 palavras no total, zero introdução): `+ cache 60s em /api/economics; - removida leitura repetida de System::new_all(); + guard anti-fila nos hooks PreToolUse`.".into(),
            must_contain: vec!["cache".into(), "hook".into()],
            must_not_contain: vec!["Claro,".into(), "Aqui está".into(), "Thinking Process:".into()],
            require_json: false,
            max_words: Some(65),
            weight: 2,
            enabled: true,
            is_builtin: true,
            curated_by: "builtin".into(),
            local_only: false,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        ArenaTaskRow {
            id: "bi_race_debug".into(),
            suite: "raciocinio".into(),
            title: "Diagnóstico de Race Condition Async".into(),
            category: "debugging".into(),
            prompt: "Analise: `if (!queue.isFull()) { await db.insert(job); queue.push(job); }`. Explique em 2 frases qual o bug de concorrência (TOCTOU / race condition) quando 3 requisições chegam juntas e dê a correção em 1 linha usando lock/verificação atômica antes do await.".into(),
            must_contain: vec!["race".into(), "await".into()],
            must_not_contain: vec!["Thinking Process:".into()],
            require_json: false,
            max_words: Some(110),
            weight: 3,
            enabled: true,
            is_builtin: true,
            curated_by: "builtin".into(),
            local_only: false,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        ArenaTaskRow {
            id: "bi_brl_parser".into(),
            suite: "raciocinio".into(),
            title: "Parser BRL Edge-Cases (R$ 1.250,50)".into(),
            category: "coding".into(),
            prompt: "Escreva em JS uma função `parseBrlToCents(raw)` que aceita `'R$ 1.250,50'`, `'1250.50'` e `'0,99'` e devolve inteiros em centavos (`125050`, `125050`, `99`), retornando `null` se inválido. Sem dependências externas.".into(),
            must_contain: vec!["function parseBrlToCents".into(), "Math.round".into(), "null".into()],
            must_not_contain: vec!["TODO".into()],
            require_json: false,
            max_words: Some(160),
            weight: 3,
            enabled: true,
            is_builtin: true,
            curated_by: "builtin".into(),
            local_only: false,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        ArenaTaskRow {
            id: "bi_api_contract".into(),
            suite: "raciocinio".into(),
            title: "JSON de Revisão de Risco (Driver → Reviewer)".into(),
            category: "tool_calling".into(),
            prompt: "Um diff remove validação `requireAdmin(event)` de `DELETE /api/users/[id]`. Responda APENAS com JSON válido: `{\"verdict\":\"blocker\",\"risk\":\"...\",\"fix\":\"...\"}`.".into(),
            must_contain: vec!["blocker".into(), "requireAdmin".into()],
            must_not_contain: vec!["```".into(), "Thinking Process:".into()],
            require_json: true,
            max_words: Some(60),
            weight: 3,
            enabled: true,
            is_builtin: true,
            curated_by: "builtin".into(),
            local_only: false,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        ArenaTaskRow {
            id: "bi_fast_classify".into(),
            suite: "velocidade_resumo".into(),
            title: "Roteador de Intent (JSON Ultra-Rápido)".into(),
            category: "tool_calling".into(),
            prompt: "Classifique a tarefa: 'Escreva testes unitários para formatMoney.ts'. Responda APENAS JSON válido: {\"route\":\"local\"|\"frontier\",\"reason\":\"...\"}.".into(),
            must_contain: vec!["local".into(), "route".into()],
            must_not_contain: vec!["```".into()],
            require_json: true,
            max_words: Some(35),
            weight: 2,
            enabled: true,
            is_builtin: true,
            curated_by: "builtin".into(),
            local_only: false,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        ArenaTaskRow {
            id: "bi_fast_log".into(),
            suite: "velocidade_resumo".into(),
            title: "Compressão de Log de Build (2 linhas)".into(),
            category: "summary".into(),
            prompt: "Extraia a causa raiz e o arquivo/linha em no máximo 30 palavras: `error[E0308]: mismatched types --> src/api.rs:142:9 | expected usize, found i64 | note: 42 warnings omitted`.".into(),
            must_contain: vec!["src/api.rs".into(), "142".into(), "usize".into()],
            must_not_contain: vec!["Thinking Process:".into()],
            require_json: false,
            max_words: Some(40),
            weight: 2,
            enabled: true,
            is_builtin: true,
            curated_by: "builtin".into(),
            local_only: false,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        ArenaTaskRow {
            id: "bi_fast_commit".into(),
            suite: "velocidade_resumo".into(),
            title: "Mensagem de Commit Convencional".into(),
            category: "summary".into(),
            prompt: "Gere UMA linha de commit Conventional Commits (ex: `perf(cache): ...`, máximo 14 palavras) para: 'adicionado cache em RAM de 60s no endpoint de custos reduzindo latência de 17s para 2ms'.".into(),
            must_contain: vec![":".into()],
            must_not_contain: vec!["```".into(), "Aqui está".into()],
            require_json: false,
            max_words: Some(20),
            weight: 1,
            enabled: true,
            is_builtin: true,
            curated_by: "builtin".into(),
            local_only: false,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
    ]);

    for t in builtins {
        if !existing_ids.contains(&t.id) {
            db.upsert_arena_task(&t)?;
        }
    }
    Ok(())
}

/// Universal Day-0 + Repo DNA + Real Prompt Replay generator — works brilliantly for ANY
/// developer stack (11+ languages) AND non-dev/product users even on their very first click!
pub fn generate_profile_suite(db: &Db, req: &ProfileSuiteReq) -> Result<Vec<ArenaTaskRow>> {
    generate_profile_suite_inner(db, req, req.include_replay)
}

fn generate_profile_suite_inner(
    db: &Db,
    req: &ProfileSuiteReq,
    scan_replay: bool,
) -> Result<Vec<ArenaTaskRow>> {
    let now = Utc::now().to_rfc3339();
    let is_en = req.language.eq_ignore_ascii_case("en");

    let mut tasks: Vec<ArenaTaskRow> = Vec::new();
    let mk = |id: &str, title: &str, cat: &str, prompt: String, mc: Vec<&str>, mnc: Vec<&str>, json_req: bool, max_w: Option<u32>, weight: u8, by: &str| ArenaTaskRow {
        id: id.into(),
        suite: "personal".into(),
        title: title.into(),
        category: cat.into(),
        prompt,
        must_contain: mc.into_iter().map(String::from).collect(),
        must_not_contain: mnc.into_iter().map(String::from).collect(),
        require_json: json_req,
        max_words: max_w,
        weight,
        enabled: true,
        is_builtin: false,
        curated_by: by.into(),
        local_only: by == "repo_dna" || by == "replay",
        created_at: now.clone(),
        updated_at: now.clone(),
    };

    // 1. REAL REPO DNA TASKS (grounded in actual code & commits from the user's repo!)
    let dna = req.repo_path.as_deref().and_then(scan_repo_dna);
    if let Some(ref d) = dna {
        if let Some((rel_path, snippet)) = d.sample_snippets.first() {
            let short_snip: String = snippet.chars().take(900).collect();
            let prompt = if is_en {
                format!(
                    "Inspect this real snippet from `{rel_path}` in `{}` ({}):\n```\n{short_snip}\n```\nList 2 concrete edge-cases or bug risks and write a minimal unit test covering one of them. Be concise (<= 160 words).",
                    d.repo_name,
                    d.languages.join("/")
                )
            } else {
                format!(
                    "Analise este trecho real de `{rel_path}` no projeto `{}` ({}):\n```\n{short_snip}\n```\nListe 2 edge-cases ou riscos concretos e escreva 1 teste unitário enxuto cobrindo um deles. Seja direto (<= 160 palavras).",
                    d.repo_name,
                    d.languages.join("/")
                )
            };
            tasks.push(mk(
                "pers_dna_file_1",
                &format!("Código real: {rel_path}"),
                "testing",
                prompt,
                vec!["test"],
                vec!["Thinking Process:", "TODO"],
                false,
                Some(185),
                3,
                "repo_dna",
            ));
        }
        if let Some((rel_path, snippet)) = d.sample_snippets.get(1) {
            let short_snip: String = snippet.chars().take(800).collect();
            let prompt = if is_en {
                format!(
                    "Return ONLY valid JSON (no markdown) reviewing this real file `{rel_path}` from `{}`: {{\"summary\":\"1 sentence\",\"risk\":\"low|medium|high\",\"next_refactor\":\"1 concrete improvement\"}}.\n\n{short_snip}",
                    d.repo_name
                )
            } else {
                format!(
                    "Retorne APENAS JSON válido (sem markdown) revisando este arquivo real `{rel_path}` de `{}`: {{\"summary\":\"1 frase\",\"risk\":\"low|medium|high\",\"next_refactor\":\"1 melhoria concreta\"}}.\n\n{short_snip}",
                    d.repo_name
                )
            };
            tasks.push(mk(
                "pers_dna_json_review",
                &format!("Revisão JSON real: {rel_path}"),
                "tool_calling",
                prompt,
                vec!["summary", "risk", "next_refactor"],
                vec!["```", "Thinking Process:"],
                true,
                Some(85),
                3,
                "repo_dna",
            ));
        }
        if !d.recent_commits.is_empty() {
            let commits_str = d.recent_commits.join(" | ");
            let prompt = if is_en {
                format!(
                    "Summarize these real recent commits from `{}` in 3 executive bullet points (<= 55 words, zero preamble): {commits_str}",
                    d.repo_name
                )
            } else {
                format!(
                    "Resuma os últimos commits reais de `{}` em 3 bullets executivos em português (<= 55 palavras, zero introdução): {commits_str}",
                    d.repo_name
                )
            };
            tasks.push(mk(
                "pers_dna_commits",
                &format!("Resumo real de commits ({})", d.repo_name),
                "summary",
                prompt,
                vec![],
                vec!["Thinking Process:", "Aqui está", "Sure,"],
                false,
                Some(65),
                2,
                "repo_dna",
            ));
        }
    }

    // 2. SANITIZED REAL PROMPT REPLAY (from Claude / Codex / Antigravity history)
    if scan_replay {
        let replays = extract_recent_user_prompts(2);
        for (idx, (prov, user_prompt)) in replays.into_iter().enumerate() {
            let short_title: String = user_prompt.chars().take(42).collect();
            let prompt = if is_en {
                format!(
                    "Real past request from the user ({prov}): \"{user_prompt}\"\nProvide a sharp, actionable technical plan + concrete first step in <= 110 words (no fluff)."
                )
            } else {
                format!(
                    "Pedido real recente do usuário ({prov}): \"{user_prompt}\"\nEntregue um plano técnico cirúrgico + primeiro passo concreto em até 110 palavras (direto ao ponto, sem enrolação)."
                )
            };
            tasks.push(mk(
                &format!("pers_replay_{idx}"),
                &format!("Replay ({prov}): {short_title}…"),
                "debugging",
                prompt,
                vec![],
                vec!["Thinking Process:", "Claro,"],
                false,
                Some(125),
                2,
                "replay",
            ));
        }
    }

    // 3. UNIVERSAL STACK / ROLE TASKS (works for ALL 11+ stacks & non-dev Day-0 users!)
    let stack_key = req.stack.trim().to_ascii_lowercase();
    let role_key = req.role.trim().to_ascii_lowercase();
    let stack_tasks: Vec<ArenaTaskRow> = if role_key == "product_writing" || stack_key == "general" {
        vec![
            mk(
                "pers_prod_prd",
                "Spec de Feature em 4 Bullets",
                "summary",
                "Transforme esta ideia em uma mini-spec executiva (Problema, Solução, Métrica de Sucesso, Risco) em até 90 palavras: 'Notificar usuários quando a assinatura de IA passar de 80% da cota de 5h e sugerir modelo alternativo'.".into(),
                vec!["Problema", "Solução", "Risco"],
                vec!["Thinking Process:", "Claro,"],
                false,
                Some(105),
                3,
                "onboarding",
            ),
            mk(
                "pers_prod_json",
                "Triagem Estruturada de Feedback (JSON)",
                "tool_calling",
                "Extraia APENAS JSON válido (sem crases): {\"sentiment\":\"negative\",\"priority\":\"high\",\"action\":\"...\"} do relato: 'A tela congela 8 segundos toda vez que troco de aba no dashboard'.".into(),
                vec!["sentiment", "priority", "action"],
                vec!["```", "Thinking Process:"],
                true,
                Some(55),
                3,
                "onboarding",
            ),
        ]
    } else {
        match stack_key.as_str() {
            "go" => vec![
                mk(
                    "pers_go_ctx",
                    "Go Worker Pool com Context Cancel",
                    "coding",
                    "Escreva em Go uma função `RunBounded(ctx context.Context, jobs []func() error, limit int) error` usando canal buffered (sem libs externas) que respeita `ctx.Done()` e retorna o primeiro erro. Só código.".into(),
                    vec!["context.Context", "ctx.Done()", "chan"],
                    vec!["TODO", "Thinking Process:"],
                    false,
                    Some(170),
                    3,
                    "onboarding",
                ),
                mk(
                    "pers_go_test",
                    "Table-Driven Test em Go",
                    "testing",
                    "Escreva um teste table-driven `TestParseCents(t *testing.T)` em Go usando `t.Run` testando 3 casos (válido, zero, negativo/inválido). Só código.".into(),
                    vec!["testing.T", "t.Run", "TestParseCents"],
                    vec!["TODO"],
                    false,
                    Some(150),
                    2,
                    "onboarding",
                ),
            ],
            "php" => vec![
                mk(
                    "pers_php_laravel",
                    "Laravel FormRequest + Service Seguro",
                    "coding",
                    "Escreva em PHP 8.3 (Laravel) um método `calculateTotalCents(array $items): int` com tipagem estrita que valida quantidades >= 0 e evita float drift usando inteiros. Só código.".into(),
                    vec!["function calculateTotalCents", "int", "array"],
                    vec!["TODO", "Thinking Process:"],
                    false,
                    Some(150),
                    3,
                    "onboarding",
                ),
                mk(
                    "pers_php_sql",
                    "Eloquent Query sem N+1",
                    "sql",
                    "Mostre como corrigir N+1 ao listar `Order` com `customer` e `items` em Laravel usando `with(...)` e filtrando apenas pedidos pagos dos últimos 30 dias. Máximo 70 palavras.".into(),
                    vec!["with(", "where"],
                    vec!["Thinking Process:"],
                    false,
                    Some(85),
                    2,
                    "onboarding",
                ),
            ],
            "java" => vec![
                mk(
                    "pers_java_record",
                    "Java 21 Record + Validação Imutável",
                    "coding",
                    "Escreva um `record MoneyAmount(long cents, String currency)` em Java 21 com compact constructor validando `cents >= 0` e `currency` com 3 letras maiúsculas, lançando `IllegalArgumentException`. Só código.".into(),
                    vec!["record MoneyAmount", "IllegalArgumentException"],
                    vec!["TODO"],
                    false,
                    Some(140),
                    3,
                    "onboarding",
                ),
            ],
            "csharp" => vec![
                mk(
                    "pers_cs_async",
                    "C# .NET Async com CancellationToken",
                    "coding",
                    "Escreva em C# um método `Task<int> FetchCountAsync(HttpClient http, string url, CancellationToken ct)` com `GetAsync` + `EnsureSuccessStatusCode` sem `.Result` bloqueante. Só código.".into(),
                    vec!["CancellationToken", "EnsureSuccessStatusCode", "async Task"],
                    vec![".Result", "TODO"],
                    false,
                    Some(140),
                    3,
                    "onboarding",
                ),
            ],
            "flutter" => vec![
                mk(
                    "pers_flutter_widget",
                    "Flutter Responsive Card + Semântica A11y",
                    "coding",
                    "Escreva um `StatelessWidget` enxuto em Dart/Flutter usando `Semantics` e `const` constructors exibindo título e preço com proteção contra overflow (`TextOverflow.ellipsis`). Só código.".into(),
                    vec!["StatelessWidget", "Semantics", "TextOverflow.ellipsis"],
                    vec!["TODO"],
                    false,
                    Some(160),
                    3,
                    "onboarding",
                ),
            ],
            "swift" => vec![
                mk(
                    "pers_swift_actor",
                    "Swift Actor Cache Thread-Safe",
                    "coding",
                    "Escreva um `actor MemoryCache<Value: Sendable>` em Swift com `get(_ key: String) -> Value?` e `set(_ key: String, value: Value)` thread-safe. Só código.".into(),
                    vec!["actor MemoryCache", "Sendable"],
                    vec!["TODO"],
                    false,
                    Some(130),
                    3,
                    "onboarding",
                ),
            ],
            "python" => vec![
                mk(
                    "pers_py_path",
                    "Python Path Traversal Guard + Type Hints",
                    "coding",
                    "Escreva em Python 3.11+ `def safe_join(base: Path, rel: str) -> Path` usando `pathlib.Path.resolve()` que lança `ValueError` se o destino escapar de `base`. Só código.".into(),
                    vec!["Path", "resolve()", "ValueError"],
                    vec!["os.system", "TODO"],
                    false,
                    Some(140),
                    3,
                    "onboarding",
                ),
                mk(
                    "pers_py_pytest",
                    "Pytest Parametrize Enxuto",
                    "testing",
                    "Escreva um teste com `@pytest.mark.parametrize` cobrindo 3 entradas (normal, `../escape`, vazio) para `safe_join`. Só código.".into(),
                    vec!["pytest.mark.parametrize", "pytest.raises"],
                    vec!["TODO"],
                    false,
                    Some(140),
                    2,
                    "onboarding",
                ),
            ],
            "rust" => vec![
                mk(
                    "pers_rust_ttl",
                    "Rust Cache TTL sem .unwrap()",
                    "coding",
                    "Escreva em Rust `pub fn get_fresh(map: &Mutex<HashMap<String, (Instant, String)>>, key: &str, ttl: Duration) -> Option<String>` sem usar `.unwrap()`. Só código.".into(),
                    vec!["Mutex", "Instant", "Duration", "Option<String>"],
                    vec![".unwrap()", "TODO"],
                    false,
                    Some(150),
                    3,
                    "onboarding",
                ),
            ],
            "sql" => vec![
                mk(
                    "pers_sql_cte",
                    "Postgres CTE Agregação Segura",
                    "sql",
                    "Escreva uma query PostgreSQL com `WITH` (CTE) calculando receita líquida mensal (`COALESCE(SUM(amount_cents), 0)`) ignorando linhas com `deleted_at IS NOT NULL`, ordenada por mês. Só SQL.".into(),
                    vec!["WITH", "COALESCE", "deleted_at IS NULL", "GROUP BY"],
                    vec!["DROP", "DELETE"],
                    false,
                    Some(110),
                    3,
                    "onboarding",
                ),
            ],
            _ => vec![
                mk(
                    "pers_ts_swr",
                    "TypeScript SWR Cache 0ms sem `any`",
                    "coding",
                    "Escreva em TypeScript `getCached<T>(key: string): T | null` e `setCached<T>(key: string, data: T): void` usando `Map<string, { data: unknown; ts: number }>` com TTL de 30s, sem usar `any`. Só código.".into(),
                    vec!["getCached", "setCached", "Map<string"],
                    vec![": any", "TODO"],
                    false,
                    Some(150),
                    3,
                    "onboarding",
                ),
            ],
        }
    };

    for t in stack_tasks {
        if tasks.len() < 6 {
            tasks.push(t);
        }
    }

    // Ensure at least 1 strict JSON tool-calling test exists in every personal suite
    if !tasks.iter().any(|t| t.require_json) {
        tasks.push(mk(
            "pers_strict_json",
            "Tool-Call JSON Estrito (Agente Local)",
            "tool_calling",
            "Responda APENAS JSON válido (sem crases, sem texto extra): {\"engine\":\"local\",\"files\":[\"src/app.ts\"],\"verify\":\"npm test\",\"confidence\":0.92}.".into(),
            vec!["engine", "files", "verify"],
            vec!["```", "Thinking Process:"],
            true,
            Some(45),
            3,
            "onboarding",
        ));
    }

    db.replace_personal_arena_tasks(&tasks)
}

/// Convenience wrapper preserved for backward compatibility (`POST /api/arena/tasks/generate-personal`).
pub fn generate_personal_suite(db: &Db) -> Result<Vec<ArenaTaskRow>> {
    let repos = discover_active_repos(db);
    let primary_repo = repos.first().map(|r| r.path.clone());
    let dna_lang = primary_repo
        .as_deref()
        .and_then(scan_repo_dna)
        .and_then(|d| d.languages.first().cloned())
        .unwrap_or_else(|| "typescript".to_string());
    let stack = match dna_lang.to_ascii_lowercase().as_str() {
        "rust" => "rust",
        "python" => "python",
        "go" => "go",
        "php" => "php",
        "java/kotlin" => "java",
        "c#/.net" => "csharp",
        "dart" => "flutter",
        "swift" => "swift",
        _ => "typescript",
    };
    generate_profile_suite_inner(
        db,
        &ProfileSuiteReq {
            role: "fullstack".into(),
            stack: stack.into(),
            language: "pt".into(),
            repo_path: primary_repo,
            include_replay: true,
        },
        true,
    )
}

/// Extracts a JSON array or object cleanly from a model response that may contain markdown fences.
pub fn extract_json_payload(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Some(v);
    }
    // Strip ```json ... ``` fenced block
    if let Some(start) = trimmed.find("```") {
        let after = &trimmed[start + 3..];
        let body = after.strip_prefix("json").unwrap_or(after).trim_start();
        if let Some(end) = body.find("```") {
            if let Ok(v) = serde_json::from_str::<Value>(body[..end].trim()) {
                return Some(v);
            }
        }
    }
    // Find outermost [...] or {...}
    for (open, close) in [('[', ']'), ('{', '}')] {
        if let (Some(a), Some(b)) = (trimmed.find(open), trimmed.rfind(close)) {
            if b > a {
                if let Ok(v) = serde_json::from_str::<Value>(&trimmed[a..=b]) {
                    return Some(v);
                }
            }
        }
    }
    None
}

/// Curates custom tasks pushed directly from Claude / Codex / Gemini via MCP (`equinox_arena_curate`)
/// or via our 1-click Frontier Co-Design endpoint!
pub fn curate_tasks_from_frontier(
    db: &Db,
    tx: &broadcast::Sender<String>,
    curated_by: &str,
    replace_personal: bool,
    incoming: Vec<UpsertArenaTaskReq>,
) -> Result<Vec<ArenaTaskRow>> {
    curate_tasks_from_frontier_with_sensitivity(db, tx, curated_by, replace_personal, false, incoming)
}

pub fn curate_tasks_from_frontier_with_sensitivity(
    db: &Db,
    tx: &broadcast::Sender<String>,
    curated_by: &str,
    replace_personal: bool,
    force_local_only: bool,
    incoming: Vec<UpsertArenaTaskReq>,
) -> Result<Vec<ArenaTaskRow>> {
    if incoming.is_empty() {
        return Err(anyhow!("Envie pelo menos 1 tarefa em `tasks`."));
    }
    let now = Utc::now().to_rfc3339();
    let curator = curated_by.trim().to_ascii_lowercase();
    let curator = if curator.is_empty() { "frontier".to_string() } else { curator };

    let mut prepared = Vec::new();
    for (idx, item) in incoming.into_iter().take(8).enumerate() {
        if item.title.trim().is_empty() || item.prompt.trim().is_empty() {
            continue;
        }
        let id = item
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| format!("cur_{}_{}", &Uuid::new_v4().simple().to_string()[..6], idx));
        let suite = item
            .suite
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "personal".to_string());
        let task_curator = item.curated_by.unwrap_or_else(|| curator.clone());
        let task_curator_low = task_curator.trim().to_ascii_lowercase();
        let local_only = force_local_only
            || suite.trim().eq_ignore_ascii_case("personal")
            || matches!(
                task_curator_low.as_str(),
                "local" | "repo_dna" | "replay" | "ai_codesign" | "frontier" | "claude" | "codex" | "gemini"
            )
            || !matches!(task_curator_low.as_str(), "builtin" | "user");
        prepared.push(ArenaTaskRow {
            id,
            suite,
            title: item.title.trim().to_string(),
            category: if item.category.trim().is_empty() {
                "coding".to_string()
            } else {
                item.category.trim().to_string()
            },
            prompt: item.prompt.trim().to_string(),
            must_contain: item.must_contain,
            must_not_contain: item.must_not_contain,
            require_json: item.require_json,
            max_words: item.max_words,
            weight: item.weight.unwrap_or(2).clamp(1, 3),
            enabled: item.enabled.unwrap_or(true),
            is_builtin: false,
            curated_by: task_curator,
            local_only,
            created_at: now.clone(),
            updated_at: now.clone(),
        });
    }

    if prepared.is_empty() {
        return Err(anyhow!("Nenhuma tarefa válida encontrada no payload."));
    }
    let saved = if replace_personal {
        db.replace_personal_arena_tasks(&prepared)?
    } else {
        db.upsert_arena_tasks_batch_returning(&prepared)?
    };
    let _ = db.log_event(
        "arena",
        &curator,
        &format!("Arena curada por {curator} ({} tarefas)", saved.len()),
        "Suite personalizada pronta para benchmark local.",
        0,
        0,
    );
    let _ = tx.send(json!({"type": "arena_updated", "data": {"curated_by": curator, "count": saved.len()}}).to_string());
    Ok(saved)
}

/// 1-Click Frontier Co-Design: Equinox talks to the user's Claude / Codex / Gemini (or local GPU)
/// passing real Repo DNA + sanitized Prompt Replay + Shared Brain + past local failures, and receives
/// a bespoke JSON benchmark suite crafted specifically for THIS user!
/// C15-H01: Resolves the Co-Design target repo strictly honoring explicit omission and preventing
/// implicit repo fallback for external cloud architects (`claude`/`codex`/`gemini`).
/// C18-H03 + C19-H02: Centralized sensitivity predicate shared across cloud gating and consent!
fn is_arena_task_sensitive(t: &ArenaTaskRow) -> bool {
    let curator_low = t.curated_by.trim().to_ascii_lowercase();
    t.local_only
        || t.suite.trim().eq_ignore_ascii_case("personal")
        || matches!(
            curator_low.as_str(),
            "repo_dna" | "replay" | "local" | "ai_codesign"
        )
}

/// C18-H03 + C19-H02: Validates outbound cloud benchmark eligibility upfront (fail-closed!).
/// - Sensitive / `local_only` / auto-harvested / co-designed tasks stay local-only unless explicitly approved.
/// - Unisolated `gemini` benchmark runner is blocked on sensitive tasks even if approved.
fn validate_arena_cloud_policy(
    selected_tasks: &[ArenaTaskRow],
    targets: &[ArenaResolvedTarget],
    allow_external_personal_tasks: bool,
) -> Result<()> {
    let has_cloud = targets.iter().any(|t| t.is_cloud());
    if !has_cloud {
        return Ok(());
    }
    let has_sensitive = selected_tasks.iter().any(is_arena_task_sensitive);
    if has_sensitive && !allow_external_personal_tasks {
        return Err(anyhow!(
            "Tarefas pessoais ou sensíveis (repositório, histórico ou co-criadas localmente) ficam apenas na GPU local por padrão. Remova competidores da nuvem ou aprove explicitamente o envio externo."
        ));
    }
    let has_gemini = targets.iter().any(|t| match t {
        ArenaResolvedTarget::Cloud { model, provider } => {
            provider.eq_ignore_ascii_case("gemini")
                || model.to_ascii_lowercase().starts_with("gemini/")
        }
        ArenaResolvedTarget::Local { .. } => false,
    });
    if has_sensitive && has_gemini {
        return Err(anyhow!(
            "Competidor `gemini` bloqueado para tarefas pessoais/sensíveis (fail-closed): CLI sem modo tool-disabled/no-MCP verificado."
        ));
    }
    Ok(())
}

/// C18-H03: Final secret-redaction + fail-closed unresolved-secret barrier before cloud Arena dispatch.
fn prepare_arena_cloud_prompt(raw: &str) -> Result<String> {
    let sanitized = crate::review::redact_secrets_in_diff(raw);
    let sanitized = redact_secrets(&sanitized).replace("[REDACTED]", "[REDACTED_SECRET]");
    if crate::review::has_unresolved_secret_marker(&sanitized) {
        return Err(anyhow!(
            "Envio Arena cloud bloqueado por segurança: credencial não redigida detectada no prompt."
        ));
    }
    Ok(sanitized)
}

fn resolve_codesign_repo(
    architect: &str,
    requested_repo: Option<&str>,
    omit_repo: bool,
    discovered: &[DetectedRepo],
) -> Option<String> {
    let explicit = requested_repo
        .filter(|s| !s.trim().is_empty())
        .map(String::from);
    if explicit.is_some() {
        return explicit;
    }
    if omit_repo || architect != "local" {
        return None;
    }
    discovered.first().map(|r| r.path.clone())
}

/// C15-H02 + C17-H02 + C18-H02: Scopes failed local work-order summaries strictly to `chosen_repo`
/// preserving native path bytes (only using `.trim()` to reject blank inputs) and comparing via
/// filesystem-aware `config::canonical_repo_key`.
fn collect_scoped_past_failures(db: &Db, chosen_repo: Option<&str>) -> Vec<String> {
    let Some(repo) = chosen_repo.filter(|s| !s.trim().is_empty()) else {
        return Vec::new();
    };
    if !Path::new(repo).exists() {
        return Vec::new();
    }
    let target_key = config::canonical_repo_key(repo);
    if target_key.is_empty() {
        return Vec::new();
    }
    db.list_work_orders(30)
        .unwrap_or_default()
        .into_iter()
        .filter(|w| {
            w.assigned_engine == "local"
                && w.status == "failed"
                && !w.repo_path.trim().is_empty()
                && Path::new(&w.repo_path).exists()
                && config::canonical_repo_key(&w.repo_path) == target_key
        })
        .take(4)
        .map(|w| {
            let safe_title = redact_secrets(&w.title);
            let err_snip: String = w.error.as_deref().unwrap_or("falhou").chars().take(80).collect();
            let safe_err = redact_secrets(&err_snip);
            format!("- {safe_title} ({safe_err})")
        })
        .collect()
}

pub async fn co_design_suite_with_ai(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    req: CoDesignReq,
) -> Result<(Vec<ArenaTaskRow>, String)> {
    let architect = req.architect.trim().to_ascii_lowercase();
    if !matches!(architect.as_str(), "claude" | "codex" | "gemini" | "local") {
        return Err(anyhow!("Arquiteto inválido `{architect}` (use claude | codex | gemini | local)."));
    }

    let repos = discover_active_repos(db);
    let chosen_repo = resolve_codesign_repo(
        &architect,
        req.repo_path.as_deref(),
        req.omit_repo,
        &repos,
    );
    if architect != "local" {
        if let Some(ref r) = chosen_repo {
            if !Path::new(r).is_dir() || config::canonical_repo_key(r).is_empty() {
                return Err(anyhow!(
                    "Co-Design cloud bloqueado: caminho de repositório inválido ou não resolvível no disco."
                ));
            }
        }
    }
    let dna = chosen_repo.as_deref().and_then(scan_repo_dna);
    // C15-H02: Never leak unscoped global prompt history or cross-project shared memory to cloud architects!
    let replays = if architect == "local" {
        extract_recent_user_prompts(5)
    } else {
        Vec::new()
    };
    let digest = if architect == "local" {
        // C16-H01: Keep shared digest strictly local-only until a canonical repo-isolated external
        // digest exists (prevents cross-project inbox/lease/global-memory leaks to cloud architects!).
        if let Some(ref d) = dna {
            brain::build_compact_digest(db, Some(d.repo_name.as_str()), &architect, 1400)
                .map(|x| x.markdown)
                .unwrap_or_default()
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    // Real past local failures SCOPED strictly to `chosen_repo` and secret-redacted!
    let past_failures = collect_scoped_past_failures(db, chosen_repo.as_deref());

    let mut dossier = String::new();
    if let Some(ref d) = dna {
        dossier.push_str(&format!(
            "REPO REAL: {} ({})\nLinguagens: {}\nFrameworks: {}\nCommits recentes: {}\n",
            d.repo_name,
            d.repo_path,
            d.languages.join(", "),
            d.frameworks.join(", "),
            d.recent_commits.join(" | ")
        ));
        for (rel, snip) in d.sample_snippets.iter().take(2) {
            let s: String = snip.chars().take(550).collect();
            dossier.push_str(&format!("\n--- Trecho real {rel} ---\n{s}\n"));
        }
    }
    if !replays.is_empty() {
        dossier.push_str("\nPEDIDOS REAIS RECENTES DO USUÁRIO:\n");
        for (prov, p) in &replays {
            dossier.push_str(&format!("- [{prov}] {p}\n"));
        }
    }
    if !past_failures.is_empty() {
        dossier.push_str("\nONDE MODELOS LOCAIS JÁ FALHARAM ANTES:\n");
        for f in &past_failures {
            dossier.push_str(&format!("{f}\n"));
        }
    }
    if let Some(ref note) = req.focus_note {
        if !note.trim().is_empty() {
            dossier.push_str(&format!("\nFOCO PEDIDO PELO USUÁRIO: {}\n", note.trim()));
        }
    }
    if !digest.is_empty() {
        let short_d: String = digest.chars().take(700).collect();
        dossier.push_str(&format!("\nMEMÓRIA COMPARTILHADA:\n{short_d}\n"));
    }
    // C15-H02 + C16-H02: Final centralized secret-redaction pass over the complete outbound dossier,
    // plus fail-closed check blocking cloud dispatch if any unresolved secret marker survives!
    let dossier = crate::review::redact_secrets_in_diff(&dossier);
    let dossier = redact_secrets(&dossier).replace("[REDACTED]", "[REDACTED_SECRET]");
    if architect != "local" && crate::review::has_unresolved_secret_marker(&dossier) {
        return Err(anyhow!(
            "Co-Design cloud bloqueado por segurança: credencial não redigida detectada no dossiê. Use o arquiteto `local` ou remova o segredo."
        ));
    }

    let lang_instr = if req.language.eq_ignore_ascii_case("en") {
        "Write titles and prompts in English."
    } else {
        "Escreva títulos e prompts em português do Brasil natural e direto."
    };

    let co_design_prompt = format!(
        r#"You are co-designing a hyper-personalized local LLM benchmark suite for this user inside Equinox Arena.
{lang_instr}

Based ONLY on the real user context below, generate EXACTLY 5 diverse, self-contained benchmark tasks that test how well a local GPU model (7B–24B) handles THIS user's actual codebase, style, tool-calling, debugging, and conciseness.
Rules:
1. Each prompt MUST be completely self-contained (include any tiny snippet needed) and answerable in <= 180 words.
2. Include at least 1 strict JSON task (`require_json: true`), 2 real-stack coding/testing tasks, 1 debugging/SQL/architecture task, and 1 concise summary/review task.
3. `must_contain` must list 1–3 realistic tokens/symbols that ANY correct solution will naturally include (never overly brittle!).
4. Return ONLY a raw JSON array (no markdown fences, no commentary) of 5 objects with keys:
   `title`, `category` ("coding"|"tool_calling"|"testing"|"sql"|"debugging"|"summary"), `prompt`, `must_contain` (string[]), `must_not_contain` (string[]), `require_json` (bool), `max_words` (integer), `weight` (1..3).

USER CONTEXT:
{dossier}"#
    );

    let raw_reply = if architect == "local" {
        let messages = vec![
            json!({"role": "system", "content": "Return ONLY a valid raw JSON array of 5 benchmark tasks. No markdown fences, no preamble."}),
            json!({"role": "user", "content": co_design_prompt}),
        ];
        // H2 (residual H-07A): Local Arena co-design carries repository snippets, recent prompts,
        // past failures, and shared memory — MUST enforce strict loopback-only execution!
        engine
            .chat_loopback_only(&cfg.local_engine, &messages, None, 0.25, 2200)
            .await?
            .content
    } else {
        // C16-M01: Execute external cloud Co-Design inside an empty ephemeral sandbox directory with
        // read-only, tool-disabled, no-MCP flags (never inheriting daemon cwd or workspace-write!).
        providers::run_readonly_review_cli(cfg, &architect, &co_design_prompt, None, 180).await?
    };

    let parsed_tasks: Vec<UpsertArenaTaskReq> = extract_json_payload(&raw_reply)
        .and_then(|val| {
            let arr = if val.is_array() {
                val.as_array().cloned()
            } else {
                val.get("tasks").and_then(|t| t.as_array()).cloned()
            }?;
            let list: Vec<UpsertArenaTaskReq> = arr
                .into_iter()
                .filter_map(|item| serde_json::from_value::<UpsertArenaTaskReq>(item).ok())
                .collect();
            if list.is_empty() { None } else { Some(list) }
        })
        .ok_or_else(|| {
            anyhow!(
                "{architect} respondeu sem JSON de tarefas válido. Tente novamente ou use 'Personalizar (Perfil / Repo)'."
            )
        })?;

    let force_local_only = architect == "local"
        || dna.is_some()
        || !replays.is_empty()
        || !past_failures.is_empty()
        || !digest.is_empty();
    let saved = curate_tasks_from_frontier_with_sensitivity(
        db,
        tx,
        &architect,
        true,
        force_local_only,
        parsed_tasks,
    )?;
    let msg = format!(
        "{} co-criou {} tarefas sob medida usando seu DNA real{}!",
        architect.to_uppercase(),
        saved.len(),
        dna.as_ref().map(|d| format!(" ({})", d.repo_name)).unwrap_or_default()
    );
    Ok((saved, msg))
}

/// C12-M14: Builds the semantic judge prompt using run-local opaque identifiers (`target_1`,
/// `target_2`, ...) so internal local gateway URLs, ports, and tenant paths NEVER leave the machine
/// when a cloud subscription judge is selected!
fn build_judge_prompt_and_aliases(run: &ArenaRunResult) -> (String, HashMap<String, String>) {
    let mut transcript = String::new();
    let mut alias_to_canon: HashMap<String, String> = HashMap::new();
    for (idx, mr) in run.results.iter().enumerate() {
        let alias = format!("target_{}", idx + 1);
        let canon_key = arena_model_result_key(mr, run.ollama_base.as_deref());
        alias_to_canon.insert(alias.clone(), canon_key);
        let origin_tag = if mr.provider_kind.trim().is_empty() || mr.provider_kind.eq_ignore_ascii_case("local") {
            "local".to_string()
        } else {
            format!("cloud:{}", mr.provider_kind)
        };
        transcript.push_str(&format!(
            "\n=== ALVO: {} [modelo: {} ({})] (auto: {:.1}/100, {:.0} tok/s) ===\n",
            alias, mr.model, origin_tag, mr.overall_score, mr.speed_avg_tps
        ));
        for t in &mr.tasks {
            let preview: String = t.output_preview.chars().take(360).collect();
            transcript.push_str(&format!(
                "- [{}] ({}/{} checks): {}\n",
                t.task_title, t.passed_checks, t.total_checks, preview
            ));
        }
    }

    let transcript = crate::review::redact_secrets_in_diff(&transcript);
    let transcript = redact_secrets(&transcript).replace("[REDACTED]", "[REDACTED_SECRET]");
    let prompt = format!(
        r#"You are an impartial senior engineering judge evaluating LLM benchmark outputs.
Compare the competitors strictly on technical correctness, adherence to constraints, real-world usefulness, and lack of hallucination.
Use the EXACT opaque competitor identifier shown after `ALVO:` (e.g. `target_1`, `target_2`) as the JSON map keys!
Return ONLY valid raw JSON (no markdown fences):
{{
  "summary_pt": "1-2 sentences in Brazilian Portuguese declaring the true semantic winner and why",
  "model_scores": {{ "<exact_target_id>": 0..100 }},
  "model_notes": {{ "<exact_target_id>": "1 sharp sentence in PT-BR on strengths & flaws" }}
}}

OUTPUTS TO JUDGE:
{transcript}"#
    );
    (prompt, alias_to_canon)
}

/// Cross-Provider Frontier Judge: asks Claude / Codex / Gemini (or Local GPU) to semantically grade
/// every model's outputs in a completed Arena run and persist clinical verdicts onto the run!
/// C12-M10 + C12-M14: Anonymizes local gateway endpoints behind `target_N` aliases and merges ONLY
/// `judge_verdict` inside an atomic SQLite `BEGIN IMMEDIATE` transaction AFTER inference completes
/// (never holding a DB lock during inference and never erasing concurrent blind votes!).
pub async fn judge_arena_run(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    run_id: &str,
    judge_provider: &str,
) -> Result<ArenaRunResult> {
    let judge = judge_provider.trim().to_ascii_lowercase();
    if !matches!(judge.as_str(), "claude" | "codex" | "gemini" | "local") {
        return Err(anyhow!("Juiz inválido: `{judge}`."));
    }
    let raw = db
        .get_arena_run(run_id)?
        .ok_or_else(|| anyhow!("Execução Arena `{run_id}` não encontrada."))?;
    let run_snapshot: ArenaRunResult = deserialize_arena_run(&raw)?;
    // C17-L01: Cancelled runs MUST NOT receive winner-bearing semantic judge verdicts!
    if run_snapshot.cancelled {
        return Err(anyhow!(
            "Execução cancelada não pode receber veredito semântico de vencedor."
        ));
    }
    if run_snapshot.results.is_empty() {
        return Err(anyhow!("Execução sem respostas para avaliar."));
    }

    let (prompt, alias_to_canon) = build_judge_prompt_and_aliases(&run_snapshot);
    // C17-M01: Fail closed before external cloud judging if any unresolved credential survives redaction!
    if judge != "local" && crate::review::has_unresolved_secret_marker(&prompt) {
        return Err(anyhow!(
            "Juiz cloud bloqueado por segurança: credencial não redigida detectada na transcrição. Use o juiz `local`."
        ));
    }

    let reply = if judge == "local" {
        let msgs = vec![
            json!({"role": "system", "content": "Return ONLY valid raw JSON matching the schema. No markdown."}),
            json!({"role": "user", "content": prompt}),
        ];
        // H2 (residual H-07A): Local Arena semantic judge MUST enforce strict loopback-only execution!
        engine
            .chat_loopback_only(&cfg.local_engine, &msgs, None, 0.1, 1000)
            .await?
            .content
    } else {
        // C17-M01: Route cloud judging through the isolated read-only sandbox runner (no workspace-write/cwd inherit)!
        providers::run_readonly_review_cli(cfg, &judge, &prompt, None, 180).await?
    };

    let val = extract_json_payload(&reply)
        .ok_or_else(|| anyhow!("O juiz `{judge}` não retornou JSON estruturado."))?;

    let summary_pt = val
        .get("summary_pt")
        .and_then(|v| v.as_str())
        .unwrap_or("Avaliação semântica concluída.")
        .to_string();
    let (model_scores, model_notes) =
        parse_judge_maps_typed(&run_snapshot, &val, Some(&alias_to_canon));

    let verdict = ArenaJudgeVerdict {
        judge_provider: judge,
        judged_at: Utc::now().to_rfc3339(),
        summary_pt,
        model_scores,
        model_notes,
    };
    // C12-M10: Merge ONLY `judge_verdict` onto the latest persisted run inside a BEGIN IMMEDIATE
    // transaction so any concurrent blind votes persisted during inference are 100% preserved!
    db.update_arena_run_payload_txn(run_id, |latest_raw| {
        let mut latest_run: ArenaRunResult = deserialize_arena_run(latest_raw)?;
        latest_run.judge_verdict = Some(verdict.clone());
        latest_run.mutation_revision = latest_run.mutation_revision.saturating_add(1);
        normalize_arena_run_for_read(&mut latest_run);
        let updated_json = serde_json::to_string(&latest_run)?;
        Ok((updated_json, latest_run))
    })
}

/// C11-M08 + C12-M08 + C12-M14: Normalizes AI judge `model_scores` and `model_notes` onto canonical
/// typed target keys, resolving run-local opaque aliases (`target_1`, `target_2`) first and
/// preserving case-sensitive URL paths!
fn parse_judge_maps_typed(
    run: &ArenaRunResult,
    val: &Value,
    alias_to_canon: Option<&HashMap<String, String>>,
) -> (HashMap<String, f32>, HashMap<String, String>) {
    let resolve_key = |raw_k: &str| -> Result<String> {
        let tk = raw_k.trim();
        if let Some(map) = alias_to_canon {
            if let Some(canon) = map.get(&tk.to_ascii_lowercase()) {
                return Ok(canon.clone());
            }
        }
        resolve_arena_result_key_for_run(run, tk)
    };
    let mut model_scores = HashMap::new();
    if let Some(obj) = val.get("model_scores").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(n) = v.as_f64() {
                if let Ok(canon_k) = resolve_key(k) {
                    model_scores.insert(canon_k, (n as f32).clamp(0.0, 100.0));
                }
            }
        }
    }
    let mut model_notes = HashMap::new();
    if let Some(obj) = val.get("model_notes").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                if let Ok(canon_k) = resolve_key(k) {
                    model_notes.insert(canon_k, s.to_string());
                }
            }
        }
    }
    (model_scores, model_notes)
}

/// Persists an unbiased Blind A/B Human Duel vote on a completed Arena run.
/// C11-M08 + C12-M08 + C12-M09 + C12-M10: Executes inside an atomic SQLite `BEGIN IMMEDIATE`
/// transaction, validates `task_id` membership on the run and eligible competitor, resolves votes
/// onto case-sensitive-path canonical typed keys (or `"tie"`), and never erases concurrent writes!
/// C20-M03: Detects trimmed `task_id` collisions in historical Arena runs so distinct prompts
/// (`"x"` = Sort vs `" x "` = Parse) can NEVER collapse into an invalid duel or accept votes.
fn conflicting_trimmed_task_ids(run: &ArenaRunResult) -> HashSet<String> {
    let mut conflicts: HashSet<String> = HashSet::new();
    let mut raws_by_comp_tid: HashMap<(String, String), HashSet<String>> = HashMap::new();
    let mut titles_by_tid: HashMap<String, HashSet<String>> = HashMap::new();
    let mut raws_by_tid: HashMap<String, HashSet<String>> = HashMap::new();

    for mr in &run.results {
        let comp_key = arena_model_result_key(mr, run.ollama_base.as_deref());
        for t in &mr.tasks {
            let tid = t.task_id.trim();
            if tid.is_empty() {
                continue;
            }
            let rset = raws_by_comp_tid
                .entry((comp_key.clone(), tid.to_string()))
                .or_default();
            rset.insert(t.task_id.clone());
            if rset.len() > 1 {
                conflicts.insert(tid.to_string());
            }
            raws_by_tid
                .entry(tid.to_string())
                .or_default()
                .insert(t.task_id.clone());
            let title = t.task_title.trim();
            if !title.is_empty() {
                titles_by_tid
                    .entry(tid.to_string())
                    .or_default()
                    .insert(title.to_string());
            }
        }
    }
    // C21-M01: Flag conflicting titles under a single canonical `task_id` even when raw IDs
    // were already normalized (no longer gated on `raws.len() > 1`).
    for (tid, _raws) in raws_by_tid {
        if titles_by_tid.get(&tid).is_some_and(|ts| ts.len() > 1) {
            conflicts.insert(tid);
        }
    }
    conflicts
}

pub fn record_blind_vote(
    db: &Db,
    run_id: &str,
    task_id: &str,
    winner_model: &str,
) -> Result<ArenaRunResult> {
    let tid = task_id.trim();
    if tid.is_empty() {
        return Err(anyhow!("`task_id` vazio para voto Blind A/B."));
    }
    let trimmed_winner = winner_model.trim();
    db.update_arena_run_payload_txn(run_id, |raw| {
        let mut run: ArenaRunResult = deserialize_arena_run(raw)?;
        if conflicting_trimmed_task_ids(&run).contains(tid) {
            return Err(anyhow!(
                "Tarefa `{tid}` possui colisão ambígua de IDs históricos nesta execução Arena; voto bloqueado."
            ));
        }
        let task_exists_in_run = run
            .results
            .iter()
            .any(|mr| mr.tasks.iter().any(|t| t.task_id.trim() == tid));
        if !task_exists_in_run {
            return Err(anyhow!(
                "Tarefa `{tid}` não pertence a esta execução Arena (`{run_id}`)."
            ));
        }
        // C17-M04 + C19-M04: Require at least 2 DISTINCT canonical competitors with trimmed `tid`!
        let mut distinct_for_task: Vec<String> = Vec::new();
        for mr in &run.results {
            if !mr.tasks.iter().any(|t| t.task_id.trim() == tid) {
                continue;
            }
            let cand_key = arena_model_result_key(mr, run.ollama_base.as_deref());
            if !distinct_for_task.iter().any(|k| arena_typed_keys_equal(k, &cand_key)) {
                distinct_for_task.push(cand_key);
            }
        }
        if distinct_for_task.len() < 2 {
            return Err(anyhow!(
                "A tarefa `{tid}` precisa de pelo menos 2 competidores canônicos distintos para voto Blind A/B."
            ));
        }
        let stored_winner = if trimmed_winner.eq_ignore_ascii_case("tie") {
            "tie".to_string()
        } else {
            let canon = resolve_arena_result_key_for_run(&run, trimmed_winner)?;
            let competitor_has_task = run.results.iter().any(|mr| {
                arena_typed_key_matches_result(&canon, mr, run.ollama_base.as_deref())
                    && mr.tasks.iter().any(|t| t.task_id.trim() == tid)
            });
            if !competitor_has_task {
                return Err(anyhow!(
                    "O competidor `{canon}` não possui resposta para a tarefa `{tid}` nesta execução Arena."
                ));
            }
            canon
        };
        run.blind_votes.insert(tid.to_string(), stored_winner);
        run.mutation_revision = run.mutation_revision.saturating_add(1);
        normalize_arena_run_for_read(&mut run);
        let updated_json = serde_json::to_string(&run)?;
        Ok((updated_json, run))
    })
}

/// Deterministic, zero-cost, 100% reproducible scorer using the Equinox Unified 4-Pillar Rubric:
/// - 50% Corretude Verificada (`correctness`) — real execution (Node.js / Aider Patch / BFCL / Mutation / IFEval)
/// - 25% Conformidade Estrita (`compliance`) — exact format/schema, zero `<think>` leaks
/// - 15% Edge-Cases & Resiliência (`resilience`) — hidden edge cases & negative rules
/// - 10% Eficiência & Prontidão (`efficiency`) — tok/s + latency + conciseness
pub fn score_arena_output(
    task: &ArenaTaskRow,
    raw_output: &str,
    duration_ms: u64,
    tokens_per_sec: f32,
    output_tokens: u64,
) -> ArenaTaskOutcome {
    // 1. Prefer real execution / strict schema verifier whenever registered for this task!
    if let Some(exec_outcome) = crate::arena_verifier::try_verify_task(
        task,
        raw_output,
        duration_ms,
        tokens_per_sec,
        output_tokens,
    ) {
        return exec_outcome;
    }

    // 2. Unified 4-pillar heuristic fallback for custom / natural-language / personal prompts
    let trimmed = raw_output.trim();
    let lower = trimmed.to_ascii_lowercase();
    let words = trimmed.split_whitespace().count();

    let mut checks: Vec<ArenaCheckResult> = Vec::new();
    let mut core_hits = 0usize;
    let mut core_total = 0usize;
    let mut comp_hits = 0usize;
    let mut comp_total = 0usize;
    let mut res_hits = 0usize;
    let mut res_total = 0usize;

    let non_empty = trimmed.len() >= 8;
    checks.push(ArenaCheckResult {
        label: "Resposta válida (não vazia)".into(),
        passed: non_empty,
    });
    core_total += 1;
    if non_empty { core_hits += 1; }

    let leaked_think = trimmed.contains("<think>")
        || lower.starts_with("thinking process:")
        || lower.contains("\nthinking process:");
    checks.push(ArenaCheckResult {
        label: "Sem vazamento de <think>".into(),
        passed: !leaked_think,
    });
    comp_total += 1;
    if !leaked_think { comp_hits += 1; }

    if task.require_json {
        let json_ok = serde_json::from_str::<Value>(trimmed).is_ok();
        checks.push(ArenaCheckResult {
            label: "JSON 100% válido (parseável)".into(),
            passed: json_ok,
        });
        core_total += 1;
        comp_total += 1;
        if json_ok {
            core_hits += 1;
            comp_hits += 1;
        }
    }

    for needle in &task.must_contain {
        let n = needle.trim();
        if n.is_empty() {
            continue;
        }
        let hit = lower.contains(&n.to_ascii_lowercase());
        checks.push(ArenaCheckResult {
            label: format!("Contém `{n}`"),
            passed: hit,
        });
        core_total += 1;
        if hit { core_hits += 1; }
    }

    for bad in &task.must_not_contain {
        let b = bad.trim();
        if b.is_empty() {
            continue;
        }
        let clean = !lower.contains(&b.to_ascii_lowercase());
        checks.push(ArenaCheckResult {
            label: format!("Evita `{b}`"),
            passed: clean,
        });
        res_total += 1;
        if clean { res_hits += 1; }
    }

    if let Some(max_w) = task.max_words {
        if max_w > 0 {
            let ok = words <= (max_w as usize);
            checks.push(ArenaCheckResult {
                label: format!("Enxuto (<= {max_w} palavras · deu {words})"),
                passed: ok,
            });
            comp_total += 1;
            if ok { comp_hits += 1; }
        }
    }

    let total_checks = checks.len().max(1);
    let passed_checks = checks.iter().filter(|c| c.passed).count();

    let mut correctness = if !non_empty {
        0u8
    } else {
        ((core_hits as f32 / core_total.max(1) as f32) * 100.0).round() as u8
    };
    let mut compliance = if !non_empty {
        0u8
    } else {
        ((comp_hits as f32 / comp_total.max(1) as f32) * 100.0).round() as u8
    };
    if leaked_think {
        compliance = compliance.saturating_sub(35);
        correctness = correctness.saturating_sub(15);
    }
    let resilience = if !non_empty {
        0u8
    } else if res_total > 0 {
        ((res_hits as f32 / res_total as f32) * 100.0).round() as u8
    } else {
        // Without negative/edge checks, mirror correctness gently
        correctness
    };
    let efficiency = crate::arena_verifier::compute_efficiency_score(
        duration_ms,
        tokens_per_sec,
        words,
        task.max_words,
    );

    let pillars = crate::arena_verifier::UnifiedPillarScores {
        correctness,
        compliance,
        resilience,
        efficiency,
    };
    let total_score = pillars.weighted_total();
    let quality_score = ((correctness as f32 * 50.0 + compliance as f32 * 25.0 + resilience as f32 * 15.0)
        / 90.0)
        .round()
        .clamp(0.0, 100.0) as u8;
    let preview: String = trimmed.chars().take(750).collect();

    ArenaTaskOutcome {
        task_id: task.id.clone(),
        task_title: task.title.clone(),
        category: task.category.clone(),
        weight: task.weight,
        quality_score,
        speed_score: efficiency,
        total_score,
        passed_checks,
        total_checks,
        checks,
        duration_ms,
        tokens_per_sec: (tokens_per_sec * 10.0).round() / 10.0,
        output_tokens,
        output_preview: preview,
        error: None,
        correctness_score: correctness,
        compliance_score: compliance,
        resilience_score: resilience,
        efficiency_score: efficiency,
        strict_passed: pillars.strict_passed(),
        verified_by: if task.require_json { "json_parse" } else { "static_rubric" }.into(),
    }
}

fn suite_label(suite: &str) -> &'static str {
    match suite {
        "harness_pro" => "Harness² Pro (Execução Real)",
        "personal" => "Meu Stack Real",
        "codigo_tools" => "Código & Tool Calling",
        "raciocinio" => "Raciocínio & Debug",
        "velocidade_resumo" => "Velocidade & Resumo",
        "custom" => "Minhas Tarefas",
        "all" => "Suite Completa",
        _ => "Benchmark Customizado",
    }
}

fn suite_label_en(suite: &str) -> &'static str {
    match suite {
        "harness_pro" => "Harness² Pro (Live Exec)",
        "personal" => "My Real Stack",
        "codigo_tools" => "Code & Tool Calling",
        "raciocinio" => "Reasoning & Debug",
        "velocidade_resumo" => "Speed & Summary",
        "custom" => "My Custom Tasks",
        "all" => "Full Suite",
        _ => "Custom Benchmark",
    }
}

fn build_run_summary_en(
    results: &[ArenaModelResult],
    fresh_count: usize,
    reused_count: usize,
    cancelled: bool,
) -> String {
    if cancelled {
        return "Run cancelled — partial results are kept for diagnostics only (no winner).".to_string();
    }
    if let Some(top) = results.iter().find(|r| !is_arena_result_all_errors(r)) {
        let incr_suffix = if reused_count > 0 {
            format!(" ({fresh_count} new + {reused_count} reused)")
        } else {
            String::new()
        };
        if let Some(second) = results
            .iter()
            .filter(|r| !is_arena_result_all_errors(r))
            .nth(1)
        {
            format!(
                "{} won with {:.1}/100 (pass@1: {}/{} · correctness {:.0}% · {:.0} tok/s), ahead of {} ({:.1}/100 · pass@1 {}/{}){incr_suffix}.",
                top.model,
                top.overall_score,
                top.strict_pass_count,
                top.tasks.len(),
                top.correctness_avg,
                top.speed_avg_tps,
                second.model,
                second.overall_score,
                second.strict_pass_count,
                second.tasks.len()
            )
        } else {
            format!(
                "{} scored {:.1}/100 (pass@1: {}/{} · correctness {:.0}% · {:.0} tok/s){incr_suffix}.",
                top.model,
                top.overall_score,
                top.strict_pass_count,
                top.tasks.len(),
                top.correctness_avg,
                top.speed_avg_tps
            )
        }
    } else if !results.is_empty() {
        "No winner: all targets failed execution or GPU coordination checks.".to_string()
    } else {
        "Run cancelled before finishing the first model.".to_string()
    }
}

fn build_sys_ctx_label_en(ctx: &ArenaSystemContext) -> String {
    let load_en = match ctx.load_level.as_str() {
        "heavy" => "Heavy load",
        "moderate" => "Moderate load",
        _ => "PC idle",
    };
    let mut parts = vec![load_en.to_string()];
    if let Some(gu) = ctx.gpu_util_pct {
        parts.push(format!("GPU {gu}%"));
    }
    parts.push(format!("RAM {}%", ctx.ram_used_pct));
    if ctx.cpu_load_pct > 0 {
        parts.push(format!("CPU {}%", ctx.cpu_load_pct));
    }
    if ctx.active_ai_sessions > 0 {
        let noun = if ctx.active_ai_sessions == 1 { "AI" } else { "AIs" };
        parts.push(format!("{} {noun}", ctx.active_ai_sessions));
    }
    parts.join(" · ")
}

/// Deterministic FNV-1a fingerprint of the exact task list + rubric version so incremental runs
/// never mix legacy saturated v1 scores with v2 execution-based 4-pillar scores.
pub fn compute_tasks_fingerprint(tasks: &[ArenaTaskRow]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    let mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= b as u64;
            *h = h.wrapping_mul(0x100000001b3);
        }
        *h ^= 0xff;
        *h = h.wrapping_mul(0x100000001b3);
    };
    mix(&mut h, b"rubric_v2_unified_50_25_15_10");
    for t in tasks {
        mix(&mut h, t.id.as_bytes());
        mix(&mut h, t.prompt.as_bytes());
        mix(&mut h, &[u8::from(t.require_json), t.weight]);
        if let Some(mw) = t.max_words {
            mix(&mut h, &mw.to_le_bytes());
        }
        // F-M04: Mix verification checks too so editing must_contain / must_not_contain invalidates reuse!
        mix(&mut h, &(t.must_contain.len() as u64).to_le_bytes());
        for mc in &t.must_contain {
            mix(&mut h, mc.as_bytes());
        }
        mix(&mut h, &(t.must_not_contain.len() as u64).to_le_bytes());
        for mnc in &t.must_not_contain {
            mix(&mut h, mnc.as_bytes());
        }
    }
    format!("{h:016x}")
}

/// Captures live PC load (GPU util, VRAM, RAM, CPU, active AI sessions) so every Arena score
/// and tok/s measurement carries its exact real-world operating condition.
pub fn capture_system_context(include_cpu_sample: bool) -> ArenaSystemContext {
    let hw = config::detect_hardware();
    let ram_total_gb = ((hw.ram_total_mb as f32 / 1024.0) * 10.0).round() / 10.0;
    let ram_used_mb = hw.ram_total_mb.saturating_sub(hw.ram_available_mb);
    let ram_used_gb = ((ram_used_mb as f32 / 1024.0) * 10.0).round() / 10.0;
    let ram_used_pct = if hw.ram_total_mb > 0 {
        (((ram_used_mb as f32 / hw.ram_total_mb as f32) * 100.0).round() as u8).min(100)
    } else {
        0
    };

    let (gpu_util_pct, vram_used_gb, vram_total_gb) = if let Some(ref g) = hw.gpu {
        (
            Some(g.utilization_pct.min(100) as u8),
            Some(((g.vram_used_mb as f32 / 1024.0) * 10.0).round() / 10.0),
            Some(((g.vram_total_mb as f32 / 1024.0) * 10.0).round() / 10.0),
        )
    } else {
        (None, None, None)
    };

    let cpu_load_pct = config::sample_cpu_load_pct(include_cpu_sample);

    // Fast 0ms active AI session count from warm Agora cache
    let active_ai_sessions = crate::warm_cache::get("agora")
        .and_then(|hit| serde_json::from_value::<crate::agora::AgoraSnapshot>(hit.value).ok())
        .map(|ag| {
            ag.projects
                .iter()
                .flat_map(|p| p.sessions.iter())
                .filter(|s| s.state == "working" || s.state == "needs_attention")
                .count()
        })
        .unwrap_or(0);

    let gpu_u = gpu_util_pct.unwrap_or(0);
    let (load_level, load_word, load_word_en) = if gpu_u >= 55 || ram_used_pct >= 85 || cpu_load_pct >= 72 {
        ("heavy", "Carga alta", "Heavy load")
    } else if gpu_u >= 20 || ram_used_pct >= 70 || cpu_load_pct >= 40 || active_ai_sessions >= 2 {
        ("moderate", "Carga média", "Moderate load")
    } else {
        ("calm", "PC livre", "PC idle")
    };

    let mut parts = vec![load_word.to_string()];
    let mut parts_en = vec![load_word_en.to_string()];
    if let Some(gu) = gpu_util_pct {
        parts.push(format!("GPU {gu}%"));
        parts_en.push(format!("GPU {gu}%"));
    }
    parts.push(format!("RAM {ram_used_pct}%"));
    parts_en.push(format!("RAM {ram_used_pct}%"));
    if cpu_load_pct > 0 {
        parts.push(format!("CPU {cpu_load_pct}%"));
        parts_en.push(format!("CPU {cpu_load_pct}%"));
    }
    if active_ai_sessions > 0 {
        let pt_ai = if active_ai_sessions == 1 { "IA" } else { "IAs" };
        let en_ai = if active_ai_sessions == 1 { "AI" } else { "AIs" };
        parts.push(format!("{active_ai_sessions} {pt_ai}"));
        parts_en.push(format!("{active_ai_sessions} {en_ai}"));
    }

    ArenaSystemContext {
        captured_at: Utc::now().to_rfc3339(),
        gpu_util_pct,
        vram_used_gb,
        vram_total_gb,
        ram_used_gb,
        ram_total_gb,
        ram_used_pct,
        cpu_load_pct,
        active_ai_sessions,
        load_level: load_level.to_string(),
        label_pt: parts.join(" · "),
        label_en: parts_en.join(" · "),
    }
}

/// Finds the newest complete cached `ArenaModelResult` keyed by `(is_cloud, model_lower)` for
/// targets that already ran on the EXACT same task set (`tasks_fingerprint` match) AND canonical
/// `target_ollama_base` (`F-M04` + `C10-M07` + `C10-H03`).
/// - Cloud results STRICTLY require a matching non-empty `tasks_fingerprint` (NEVER reusing legacy unfingerprinted cloud runs!).
/// - Local legacy ID-only fallback is restricted exclusively to default `http://127.0.0.1:11434` records with no explicit origin.
pub fn find_reusable_model_results_typed(
    runs: &[ArenaRunResult],
    suite: &str,
    selected_tasks: &[ArenaTaskRow],
    tasks_fp: &str,
    target_ollama_base: &str,
) -> HashMap<(bool, String), (ArenaModelResult, String, String)> {
    let mut out: HashMap<(bool, String), (ArenaModelResult, String, String)> = HashMap::new();
    if selected_tasks.is_empty() {
        return out;
    }
    let canonical_target_base =
        config::LocalEngineConfig::canonicalize_native_ollama_base(target_ollama_base)
            .unwrap_or_else(|| "http://127.0.0.1:11434".to_string());
    let expected_ids: Vec<&str> = selected_tasks.iter().map(|t| t.id.as_str()).collect();
    for run in runs {
        if run.cancelled || run.suite != suite {
            continue;
        }
        // F-M04: When a run carries a non-empty `tasks_fingerprint`, require an EXACT match —
        // NEVER fall through to task-ID equality when prompts or checks changed!
        let is_legacy_unfingerprinted = run.tasks_fingerprint.is_empty();
        if !is_legacy_unfingerprinted && run.tasks_fingerprint != tasks_fp {
            continue;
        }
        for mr in &run.results {
            if mr.tasks.len() != expected_ids.len() {
                continue;
            }
            // C15-L02: Reuse the unified `is_arena_result_all_errors` predicate!
            if is_arena_result_all_errors(mr) {
                continue;
            }
            let is_cloud = !mr.provider_kind.eq_ignore_ascii_case("local");
            let looks_like_legacy_cloud = is_cloud
                || (mr.endpoint_base.is_none()
                    && run.ollama_base.is_none()
                    && providers::parse_cloud_target(&mr.model).is_some());
            // C10-M07: Cloud results MUST NEVER reuse legacy unfingerprinted records!
            if is_legacy_unfingerprinted && looks_like_legacy_cloud {
                continue;
            }
            if is_legacy_unfingerprinted {
                let ids_match = mr
                    .tasks
                    .iter()
                    .map(|t| t.task_id.as_str())
                    .eq(expected_ids.iter().copied());
                if !ids_match {
                    continue;
                }
            }
            // F-M04 + C11-M10: Scope local Ollama reuse strictly by canonical native API base
            // (case-sensitive path!) AND preserve unknown/inferred legacy origin WITHOUT fabricating provenance!
            let mut inferred_legacy_origin = false;
            if !is_cloud {
                let explicit_origin = if mr.origin_inferred_legacy {
                    None
                } else {
                    mr.endpoint_base.as_deref().or(run.ollama_base.as_deref())
                };
                // F-M04 Cycle 10: Legacy ID-only fallback (empty `tasks_fingerprint`) is permitted
                // EXCLUSIVELY for genuinely legacy default-origin records (`explicit_origin.is_none()`)
                // when querying the canonical default `http://127.0.0.1:11434` base — NEVER on custom endpoints!
                if is_legacy_unfingerprinted
                    && (canonical_target_base != "http://127.0.0.1:11434" || explicit_origin.is_some())
                {
                    continue;
                }
                inferred_legacy_origin = mr.origin_inferred_legacy || explicit_origin.is_none();
                let mr_canon_base = explicit_origin
                    .and_then(config::LocalEngineConfig::canonicalize_native_ollama_base)
                    .unwrap_or_else(|| "http://127.0.0.1:11434".to_string());
                if mr_canon_base != canonical_target_base {
                    continue;
                }
            }
            let key = (is_cloud, mr.model.to_ascii_lowercase());
            // Runs are ordered newest-first, so first match is the freshest valid run for this target
            out.entry(key).or_insert_with(|| {
                let mut cloned = mr.clone();
                if cloned.system_context.is_none() {
                    cloned.system_context = run.system_context.clone();
                }
                if cloned.tested_at.is_none() {
                    cloned.tested_at = Some(run.created_at.clone());
                }
                if !is_cloud {
                    if inferred_legacy_origin {
                        // C11-M10: NEVER fabricate `endpoint_base` when reusing an unknown-origin legacy record!
                        cloned.endpoint_base = None;
                        cloned.origin_inferred_legacy = true;
                    } else if cloned.endpoint_base.is_none() {
                        cloned.endpoint_base = run
                            .ollama_base
                            .as_deref()
                            .and_then(config::LocalEngineConfig::canonicalize_native_ollama_base);
                        cloned.origin_inferred_legacy = false;
                    }
                }
                let origin_id = cloned
                    .reused_from_run_id
                    .clone()
                    .unwrap_or_else(|| run.id.clone());
                (cloned, origin_id, run.created_at.clone())
            });
        }
    }
    out
}

#[cfg(test)]
pub fn find_reusable_model_results(
    runs: &[ArenaRunResult],
    suite: &str,
    selected_tasks: &[ArenaTaskRow],
    tasks_fp: &str,
    target_ollama_base: &str,
) -> HashMap<String, (ArenaModelResult, String, String)> {
    find_reusable_model_results_typed(runs, suite, selected_tasks, tasks_fp, target_ollama_base)
        .into_iter()
        .map(|((_, model), val)| (model, val))
        .collect()
}

/// C16-L01: Canonical read-side normalizer shared across `get_arena_overview`, `judge_arena_run`,
/// and `record_blind_vote` so cancelled runs NEVER regain a stale winner or winner summary!
pub fn normalize_arena_run_for_read(run: &mut ArenaRunResult) {
    // C19-M04 + C20-M03: Normalize non-conflicting stored task IDs consistently on read!
    let conflicts = conflicting_trimmed_task_ids(run);
    for mr in &mut run.results {
        for t in &mut mr.tasks {
            let trimmed = t.task_id.trim();
            if trimmed.len() != t.task_id.len() && !conflicts.contains(trimmed) {
                t.task_id = trimmed.to_string();
            }
        }
    }
    if run.suite_label_en.is_empty() {
        run.suite_label_en = suite_label_en(&run.suite).to_string();
    }
    if run.cancelled {
        run.winner_model = None;
        run.judge_verdict = None;
        run.summary_pt = "Execução cancelada — resultados parciais mantidos apenas para diagnóstico (sem vencedor).".to_string();
        run.summary_en = build_run_summary_en(&run.results, run.fresh_models_count, run.reused_models_count, true);
    } else if run.summary_en.is_empty() {
        run.summary_en = build_run_summary_en(&run.results, run.fresh_models_count, run.reused_models_count, false);
    }
}

pub async fn get_arena_overview(db: &Db, cfg: &EquinoxConfig) -> ArenaOverview {
    let _ = ensure_builtin_tasks(db);
    let tasks = db.list_arena_tasks().unwrap_or_default();
    // M5 (residual H-07A): Discover Arena picker models from the EXACT same configured loopback
    // Ollama origin used by Arena execution!
    let ollama_base = resolve_arena_local_ollama_base(&cfg.local_engine);
    let ollama_endpoint = format!("{}/v1", ollama_base.trim_end_matches('/'));
    let installed_models = setup::detect_ollama_models_at(&ollama_base).await;
    let detected_repos = discover_active_repos(db);

    // C16-M01: Offer only verified isolated read-only cloud architects (`claude`/`codex`) plus `local`!
    let mut available_architects = providers::available_review_peers(cfg, None);
    available_architects.push("local".to_string());

    // Smart Day-0 Rival suggestions (best 100% GPU rivals not yet installed on THIS PC!)
    let hw = config::detect_hardware();
    let rec = catalog::recommend_for_hardware(&hw, "coding", &installed_models, &cfg.local_engine.model, false);
    let suggested_rivals: Vec<SuggestedRival> = rec
        .models
        .into_iter()
        .filter(|m| {
            m.install_method == "ollama"
                && !m.already_installed
                && (m.fit == "ideal" || m.fit == "good")
        })
        .take(3)
        .map(|m| SuggestedRival {
            id: m.id,
            name: m.name,
            size_gb: m.size_gb,
            fit_label: m.fit_label,
            tier: m.tier,
            tagline: m.tagline,
            target_endpoint: Some(ollama_endpoint.clone()),
        })
        .collect();

    let mut runs = Vec::new();
    if let Ok(raws) = db.list_arena_runs(25) {
        for r in raws {
            if let Ok(parsed) = deserialize_arena_run(&r) {
                runs.push(parsed);
            }
        }
    }

    let connected_cloud_models = providers::discover_cloud_benchmark_targets(cfg);

    let count_suite = |s: &str| tasks.iter().filter(|t| t.suite == s && t.enabled).count();
    let suite_ids = ["harness_pro", "personal", "codigo_tools", "raciocinio", "velocidade_resumo", "custom"];
    let mut tested_by_suite: HashMap<String, Vec<String>> = HashMap::new();
    let mut tested_targets_by_suite: HashMap<String, Vec<String>> = HashMap::new();
    for sid in suite_ids {
        let stasks: Vec<ArenaTaskRow> = tasks
            .iter()
            .filter(|t| t.suite == sid && t.enabled)
            .cloned()
            .collect();
        if stasks.is_empty() {
            tested_by_suite.insert(sid.to_string(), Vec::new());
            tested_targets_by_suite.insert(sid.to_string(), Vec::new());
            continue;
        }
        let fp = compute_tasks_fingerprint(&stasks);
        let reusable = find_reusable_model_results_typed(&runs, sid, &stasks, &fp, &ollama_base);
        let mut tested: Vec<String> = installed_models
            .iter()
            .filter(|m| reusable.contains_key(&(false, m.to_ascii_lowercase())))
            .cloned()
            .collect();
        let mut typed_tested: Vec<String> = Vec::new();
        for m in &installed_models {
            if reusable.contains_key(&(false, m.to_ascii_lowercase())) {
                typed_tested.push(format!("local:{}", m.to_ascii_lowercase()));
            }
        }
        for cm in &connected_cloud_models {
            if reusable.contains_key(&(true, cm.id.to_ascii_lowercase())) {
                tested.push(cm.id.clone());
                typed_tested.push(format!("cloud:{}", cm.id.to_ascii_lowercase()));
            }
        }
        for ((is_cloud, lower_m), (mr, _, _)) in &reusable {
            let tk = format!("{}:{}", if *is_cloud { "cloud" } else { "local" }, lower_m);
            if !typed_tested.contains(&tk) {
                typed_tested.push(tk);
            }
            if !tested.iter().any(|x| x.eq_ignore_ascii_case(&mr.model)) {
                tested.push(mr.model.clone());
            }
        }
        tested_by_suite.insert(sid.to_string(), tested);
        tested_targets_by_suite.insert(sid.to_string(), typed_tested);
    }

    let current_system_context = Some(capture_system_context(false));

    // Backfill EN fields on legacy saved runs so historical runs render cleanly in English too!
    let mut runs = runs;
    for r in runs.iter_mut() {
        normalize_arena_run_for_read(r);
        if let Some(ctx) = r.system_context.as_mut() {
            if ctx.label_en.is_empty() {
                ctx.label_en = build_sys_ctx_label_en(ctx);
            }
        }
        for mr in r.results.iter_mut() {
            if let Some(ctx) = mr.system_context.as_mut() {
                if ctx.label_en.is_empty() {
                    ctx.label_en = build_sys_ctx_label_en(ctx);
                }
            }
        }
    }

    let suites = vec![
        ArenaSuiteInfo {
            id: "harness_pro".into(),
            label_pt: "Harness² Pro (Execução Real)".into(),
            label_en: "Harness² Pro (Live Exec)".into(),
            description_pt: "Aider SEARCH/REPLACE, EvalPlus (10 testes), BFCL armadilha SQL, LiveCodeBench LRU+TTL, Mutação (4 bugs) e IFEval — ~25-40s/modelo.".into(),
            description_en: "Aider SEARCH/REPLACE, EvalPlus (10 tests), BFCL SQL trap, LiveCodeBench LRU+TTL, Mutation (4 bugs), and IFEval — ~25-40s/model.".into(),
            task_count: count_suite("harness_pro"),
        },
        ArenaSuiteInfo {
            id: "personal".into(),
            label_pt: "Meu Stack Real".into(),
            label_en: "My Real Stack".into(),
            description_pt: "Co-criado com suas IAs, DNA do seu repo e prompts reais.".into(),
            description_en: "Co-designed with your AIs from your repo DNA and real prompts.".into(),
            task_count: count_suite("personal"),
        },
        ArenaSuiteInfo {
            id: "codigo_tools".into(),
            label_pt: "Código & Tools".into(),
            label_en: "Code & Tools".into(),
            description_pt: "JSON estrito, código TS/SQL, teste Vitest e resumo direto em PT-BR.".into(),
            description_en: "Strict JSON, TS/SQL code, Vitest test, and concise summary.".into(),
            task_count: count_suite("codigo_tools"),
        },
        ArenaSuiteInfo {
            id: "raciocinio".into(),
            label_pt: "Raciocínio & Debug".into(),
            label_en: "Reasoning & Debug".into(),
            description_pt: "Race conditions async, edge-cases BRL e revisão de risco de segurança.".into(),
            description_en: "Async race conditions, currency edge cases, and security risk review.".into(),
            task_count: count_suite("raciocinio"),
        },
        ArenaSuiteInfo {
            id: "velocidade_resumo".into(),
            label_pt: "Velocidade & Resumo".into(),
            label_en: "Speed & Summary".into(),
            description_pt: "Classificação JSON, compressão de log e commit semântico ultra-rápidos.".into(),
            description_en: "Fast JSON classification, log compression, and semantic commit generation.".into(),
            task_count: count_suite("velocidade_resumo"),
        },
        ArenaSuiteInfo {
            id: "custom".into(),
            label_pt: "Minhas Tarefas".into(),
            label_en: "My Custom Tasks".into(),
            description_pt: "Prompts e checagens personalizados criados por você.".into(),
            description_en: "Custom prompts and checks authored by you.".into(),
            task_count: count_suite("custom"),
        },
    ];

    let active_model_endpoint =
        config::LocalEngineConfig::canonical_endpoint_identity(&cfg.local_engine.endpoint);
    ArenaOverview {
        installed_models,
        active_model: cfg.local_engine.model.clone(),
        available_architects,
        detected_repos,
        suggested_rivals,
        suites,
        tasks,
        progress: get_progress(),
        runs,
        current_system_context,
        tested_by_suite,
        node_runtime_available: crate::arena_verifier::node_available(),
        rubric_version: "v2_unified_50_25_15_10".into(),
        connected_cloud_models,
        ollama_endpoint: Some(ollama_endpoint),
        active_model_endpoint,
        tested_targets_by_suite,
    }
}

/// H-07A + H5 + M5: Strictly resolves a validated LOOPBACK native Ollama API base (preserving
/// case-sensitive gateway path prefixes!) for BOTH Arena overview discovery AND Arena execution —
/// NEVER routes locally presented benchmark prompts to a non-loopback remote endpoint!
pub(crate) fn resolve_arena_local_ollama_base(le: &crate::config::LocalEngineConfig) -> String {
    let is_ollama = crate::config::LocalEngineConfig::is_ollama_endpoint(&le.endpoint)
        || le
            .primary_backend
            .as_deref()
            .map(|b| b.eq_ignore_ascii_case("ollama"))
            .unwrap_or(false);
    if is_ollama && crate::llm::LocalEngineManager::is_loopback_endpoint(&le.endpoint) {
        if let Some(base) = crate::config::LocalEngineConfig::ollama_native_api_base_from_endpoint(&le.endpoint) {
            if crate::llm::LocalEngineManager::is_loopback_endpoint(&base) {
                return base;
            }
        }
    }
    "http://127.0.0.1:11434".to_string()
}

/// M5 + C10-H03 + C10-M06: Resolves Arena targets with explicit local vs cloud provenance and
/// strict loopback Ollama endpoint verification:
/// - Explicit typed `req.targets`: `kind == "local"` NEVER invokes `parse_cloud_target()` (even for
///   namespaced Ollama tags like `codex/gpt-5:high`!) and verifies endpoint matches `ollama_base`!
/// - Auto-discovered empty selection: ALWAYS retains `Local` provenance (NEVER classified as cloud!).
/// - Legacy untyped `req.models`: rejects ambiguous names matching BOTH local inventory AND a cloud
///   provider prefix, and verifies `req.ollama_endpoint` if provided!
pub(crate) fn resolve_arena_targets(
    req: &StartArenaRunReq,
    installed_on_target: &[String],
    ollama_base: &str,
) -> Result<Vec<ArenaResolvedTarget>> {
    let canonical_active_base =
        config::LocalEngineConfig::canonicalize_native_ollama_base(ollama_base)
            .unwrap_or_else(|| ollama_base.trim_end_matches('/').to_string());

    let verify_expected_endpoint = |raw_ep: &str| -> Result<()> {
        let ep_base = config::LocalEngineConfig::ollama_native_api_base_from_endpoint(raw_ep)
            .ok_or_else(|| anyhow!("Endpoint Ollama inválido na requisição da Arena: `{raw_ep}`."))?;
        if !crate::llm::LocalEngineManager::is_loopback_endpoint(&ep_base) {
            return Err(anyhow!(
                "Arena local bloqueou endpoint não-loopback (`{raw_ep}`)."
            ));
        }
        let canon_req = config::LocalEngineConfig::canonicalize_native_ollama_base(&ep_base)
            .unwrap_or(ep_base);
        if canon_req != canonical_active_base {
            return Err(anyhow!(
                "Endpoint Ollama da Arena mudou (`{canon_req}` != `{canonical_active_base}`). Atualize a Arena antes de iniciar o benchmark."
            ));
        }
        Ok(())
    };

    if let Some(ref req_ep) = req
        .ollama_endpoint
        .as_deref()
        .filter(|s| !s.trim().is_empty() || s.chars().any(|c| c.is_control()))
    {
        verify_expected_endpoint(req_ep)?;
    }

    if !req.targets.is_empty() {
        let mut resolved = Vec::new();
        let mut seen_canonical: HashSet<String> = HashSet::new();
        let mut missing_local = Vec::new();
        for spec in &req.targets {
            let model = spec.model.trim();
            if model.is_empty() {
                continue;
            }
            match spec.kind.trim().to_ascii_lowercase().as_str() {
                "local" => {
                    if let Some(ref ep) = spec
                        .endpoint
                        .as_deref()
                        .filter(|s| !s.trim().is_empty() || s.chars().any(|c| c.is_control()))
                    {
                        verify_expected_endpoint(ep)?;
                    }
                    if let Some(found) = installed_on_target
                        .iter()
                        .find(|im| crate::llm::ollama_model_matches(im, model))
                    {
                        // C14-M08: Deduplicate canonical resolved local targets (`rnj-1` + `rnj-1:latest`)!
                        let ck = format!("local:{canonical_active_base}:{}", found.to_ascii_lowercase());
                        if seen_canonical.insert(ck) {
                            resolved.push(ArenaResolvedTarget::Local {
                                model: found.clone(),
                                ollama_base: canonical_active_base.clone(),
                            });
                        }
                    } else {
                        missing_local.push(model.to_string());
                    }
                }
                "cloud" => {
                    let (provider, _, _) = providers::parse_cloud_target(model).ok_or_else(|| {
                        anyhow!(
                            "Alvo cloud inválido na Arena: `{model}`. Use o formato `claude/...`, `codex/...` ou `gemini/...`."
                        )
                    })?;
                    let ck = format!("cloud:{}:{}", provider.to_ascii_lowercase(), model.to_ascii_lowercase());
                    if seen_canonical.insert(ck) {
                        resolved.push(ArenaResolvedTarget::Cloud {
                            model: model.to_string(),
                            provider,
                        });
                    }
                }
                other => {
                    return Err(anyhow!(
                        "Tipo de alvo inválido na Arena (`{other}`) para `{model}` — use `local` ou `cloud`."
                    ));
                }
            }
        }
        if !missing_local.is_empty() {
            return Err(anyhow!(
                "Modelo(s) local(is) [{}] não encontrado(s) no servidor Ollama selecionado ({canonical_active_base}). Atualize a lista da Arena ou instale o modelo nesse servidor.",
                missing_local.join(", ")
            ));
        }
        return Ok(resolved);
    }

    if !req.models.is_empty() {
        let mut resolved = Vec::new();
        let mut seen_canonical: HashSet<String> = HashSet::new();
        let mut missing = Vec::new();
        for raw in &req.models {
            let m = raw.trim();
            if m.is_empty() {
                continue;
            }
            let local_match = installed_on_target
                .iter()
                .find(|im| crate::llm::ollama_model_matches(im, m));
            let cloud_match = providers::parse_cloud_target(m);
            match (local_match, cloud_match) {
                (Some(_), Some(_)) => {
                    return Err(anyhow!(
                        "Alvo Arena ambíguo `{m}`: corresponde tanto a um modelo local Ollama quanto a um alvo cloud. Reenvie usando `targets` tipado (`local` ou `cloud`)."
                    ));
                }
                (Some(found), None) => {
                    let ck = format!("local:{canonical_active_base}:{}", found.to_ascii_lowercase());
                    if seen_canonical.insert(ck) {
                        resolved.push(ArenaResolvedTarget::Local {
                            model: found.clone(),
                            ollama_base: canonical_active_base.clone(),
                        });
                    }
                }
                (None, Some((provider, _, _))) => {
                    let ck = format!("cloud:{}:{}", provider.to_ascii_lowercase(), m.to_ascii_lowercase());
                    if seen_canonical.insert(ck) {
                        resolved.push(ArenaResolvedTarget::Cloud {
                            model: m.to_string(),
                            provider,
                        });
                    }
                }
                (None, None) => {
                    missing.push(m.to_string());
                }
            }
        }
        if !missing.is_empty() {
            return Err(anyhow!(
                "Modelo(s) local(is) [{}] não encontrado(s) no servidor Ollama selecionado ({canonical_active_base}). Atualize a lista da Arena ou instale o modelo nesse servidor.",
                missing.join(", ")
            ));
        }
        return Ok(resolved);
    }

    // Empty selection -> automatically discovered Ollama inventory STRICTLY keeps `Local` provenance!
    Ok(installed_on_target
        .iter()
        .filter(|m| {
            let l = m.to_ascii_lowercase();
            !l.contains("embed") && !l.contains("nomic")
        })
        .map(|m| ArenaResolvedTarget::Local {
            model: m.clone(),
            ollama_base: canonical_active_base.clone(),
        })
        .collect())
}

#[cfg(test)]
pub(crate) fn validate_arena_requested_models(
    requested: &[String],
    installed_on_target: &[String],
    ollama_base: &str,
) -> Result<Vec<String>> {
    let req = StartArenaRunReq {
        suite: None,
        models: requested.to_vec(),
        targets: vec![],
        ollama_endpoint: None,
        task_ids: vec![],
        skip_tested: false,
        allow_external_personal_tasks: false,
    };
    resolve_arena_targets(&req, installed_on_target, ollama_base)
        .map(|v| v.into_iter().map(|t| t.model().to_string()).collect())
}

async fn run_single_ollama_prompt(
    client: &reqwest::Client,
    ollama_base: &str,
    model: &str,
    prompt: &str,
    max_tokens: u32,
) -> Result<(String, u64, f32, u64)> {
    // H-07A: Defense-in-depth — local Arena MUST NEVER send prompts to any non-loopback origin!
    if !crate::llm::LocalEngineManager::is_loopback_endpoint(ollama_base) {
        return Err(anyhow!(
            "Arena local bloqueou destino não-loopback (`{ollama_base}`) para proteger seus prompts."
        ));
    }
    let t0 = Instant::now();
    let body = json!({
        "model": model,
        "stream": false,
        "think": false,
        "messages": [
            {
                "role": "system",
                "content": "Responda de forma direta, técnica e rigorosa seguindo exatamente o formato pedido. Nunca inclua preâmbulos desnecessários."
            },
            {
                "role": "user",
                "content": prompt
            }
        ],
        "options": {
            "temperature": 0.0,
            "num_predict": max_tokens
        }
    });

    let resp = client
        .post(format!("{}/api/chat", ollama_base.trim_end_matches('/')))
        .json(&body)
        .send()
        .await?;
    if !resp.status().is_success() {
        let st = resp.status();
        let txt = resp.text().await.unwrap_or_default();
        return Err(anyhow!("Ollama HTTP {st}: {}", txt.chars().take(160).collect::<String>()));
    }
    let val: Value = resp.json().await?;
    let wall_ms = t0.elapsed().as_millis().max(1) as u64;
    let content = val
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let eval_count = val.get("eval_count").and_then(|v| v.as_u64()).unwrap_or(0);
    let eval_ns = val.get("eval_duration").and_then(|v| v.as_u64()).unwrap_or(0);
    let out_toks = if eval_count > 0 {
        eval_count
    } else {
        (content.len() as u64 / 4).max(1)
    };
    let tps = if eval_count > 0 && eval_ns > 0 {
        (eval_count as f64 / (eval_ns as f64 / 1_000_000_000.0)) as f32
    } else {
        (out_toks as f64 / (wall_ms as f64 / 1000.0)) as f32
    };
    Ok((content, wall_ms, tps, out_toks))
}

#[allow(dead_code)]
pub async fn start_arena_run(
    db: Db,
    engine: crate::llm::LocalEngineManager,
    tx: broadcast::Sender<String>,
    req: StartArenaRunReq,
) -> Result<ArenaProgressState> {
    let run_cfg = EquinoxConfig::load_or_init().unwrap_or_default();
    start_arena_run_with_config(db, run_cfg, engine, tx, req).await
}

pub async fn start_arena_run_with_config(
    db: Db,
    run_cfg: EquinoxConfig,
    engine: crate::llm::LocalEngineManager,
    tx: broadcast::Sender<String>,
    req: StartArenaRunReq,
) -> Result<ArenaProgressState> {
    if ARENA_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err(anyhow!("Já existe um benchmark Arena rodando na sua GPU."));
    }
    // C10-M09 + C11-L03 + C12-L03: Construct RAII reset guard IMMEDIATELY after acquiring
    // `ARENA_RUNNING`, install a dedicated per-run `Arc<AtomicBool>` cancel token, and perform ALL
    // teardown BEFORE releasing `ARENA_RUNNING`!
    let cancel_token = Arc::new(AtomicBool::new(false));
    if let Ok(mut slot) = active_cancel_slot().lock() {
        *slot = Some(cancel_token.clone());
    }
    struct ArenaRunningGuard {
        cancel_token: Arc<AtomicBool>,
    }
    impl Drop for ArenaRunningGuard {
        fn drop(&mut self) {
            if let Ok(mut g) = live_progress().lock() {
                g.running = false;
            }
            if let Ok(mut slot) = active_cancel_slot().lock() {
                if slot
                    .as_ref()
                    .map(|cur| Arc::ptr_eq(cur, &self.cancel_token))
                    .unwrap_or(false)
                {
                    *slot = None;
                }
            }
            ARENA_RUNNING.store(false, Ordering::SeqCst);
        }
    }
    let run_guard = ArenaRunningGuard {
        cancel_token: cancel_token.clone(),
    };

    let _ = ensure_builtin_tasks(&db);
    let all_tasks = db.list_arena_tasks()?;
    let suite = req
        .suite
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("harness_pro")
        .to_string();

    let ollama_base = resolve_arena_local_ollama_base(&run_cfg.local_engine);
    // C11-H01: NEVER turn `/api/tags` failures into an empty Vec (`unwrap_or_default()`) for local,
    // auto-discovered, or legacy untyped requests — fail closed so a local Ollama model named like a
    // cloud target (`codex/gpt-5:high`) can NEVER silently escape to a cloud subscription CLI!
    let is_pure_explicit_cloud = !req.targets.is_empty()
        && req
            .targets
            .iter()
            .filter(|s| !s.model.trim().is_empty())
            .all(|s| s.kind.trim().eq_ignore_ascii_case("cloud"));
    let installed = if is_pure_explicit_cloud {
        Vec::new()
    } else {
        setup::detect_ollama_models_live_http(&ollama_base)
            .await
            .map_err(|e| {
                anyhow!(
                    "Falha ao consultar inventário local do Ollama em `{ollama_base}/api/tags` ({e}). Benchmark cancelado (fail-closed)."
                )
            })?
    };
    let targets = resolve_arena_targets(&req, &installed, &ollama_base)?;

    if targets.is_empty() {
        return Err(anyhow!("Nenhum modelo Ollama instalado foi encontrado para testar."));
    }

    let has_cloud_target = targets.iter().any(|t| t.is_cloud());
    let all_tasks = if suite == "personal" && !all_tasks.iter().any(|t| t.suite == "personal") {
        // C18-H03: NEVER auto-harvest repo DNA / global prompt replay when cloud targets are selected!
        if has_cloud_target {
            return Err(anyhow!(
                "Suite pessoal vazia: gere ou aprove explicitamente tarefas pessoais antes de executar competidores na nuvem."
            ));
        }
        let _ = generate_personal_suite(&db);
        db.list_arena_tasks()?
    } else {
        all_tasks
    };

    let selected_tasks: Vec<ArenaTaskRow> = if !req.task_ids.is_empty() {
        let id_set: HashSet<&str> = req.task_ids.iter().map(String::as_str).collect();
        all_tasks
            .into_iter()
            .filter(|t| id_set.contains(t.id.as_str()))
            .collect()
    } else if suite == "all" {
        all_tasks.into_iter().filter(|t| t.enabled).collect()
    } else {
        all_tasks
            .into_iter()
            .filter(|t| t.suite == suite && t.enabled)
            .collect()
    };

    if selected_tasks.is_empty() {
        return Err(anyhow!("Nenhuma tarefa ativa encontrada nesta suite. Ative ou crie pelo menos 1 tarefa."));
    }

    validate_arena_cloud_policy(&selected_tasks, &targets, req.allow_external_personal_tasks)?;

    let models: Vec<String> = targets.iter().map(|t| t.model().to_string()).collect();
    let run_id = format!("arn_{}", &Uuid::new_v4().simple().to_string()[..10]);
    let tasks_fp = compute_tasks_fingerprint(&selected_tasks);

    // Incremental Reuse: when skip_tested=true, reuse prior results on this exact suite/task set
    // scoped strictly by `(is_cloud, model_lower)` and canonical Ollama origin (`C10-H03` + `C10-M07`)!
    let mut reused_results: Vec<ArenaModelResult> = Vec::new();
    let mut targets_to_run: Vec<ArenaResolvedTarget> = Vec::new();
    if req.skip_tested {
        let prior_runs: Vec<ArenaRunResult> = db
            .list_arena_runs(25)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|raw| serde_json::from_str::<ArenaRunResult>(&raw).ok())
            .collect();
        let reusable_map =
            find_reusable_model_results_typed(&prior_runs, &suite, &selected_tasks, &tasks_fp, &ollama_base);
        for target in &targets {
            let key = (target.is_cloud(), target.model().to_ascii_lowercase());
            if let Some((mut prev, origin_id, orig_ts)) = reusable_map.get(&key).cloned() {
                prev.reused_from_run_id = Some(origin_id);
                if prev.tested_at.is_none() {
                    prev.tested_at = Some(orig_ts);
                }
                reused_results.push(prev);
            } else {
                targets_to_run.push(target.clone());
            }
        }
        // If EVERY selected target was already tested, automatically run all fresh (re-test under current PC load!)
        if targets_to_run.is_empty() {
            reused_results.clear();
            targets_to_run = targets.clone();
        }
    } else {
        targets_to_run = targets.clone();
    }

    let fresh_count = targets_to_run.len();
    let reused_count = reused_results.len();
    let total_steps = targets_to_run.len() * selected_tasks.len();
    let reuse_note = if reused_count > 0 {
        let pt_reuse = if reused_count == 1 { "reaproveitado" } else { "reaproveitados" };
        format!(" (+{reused_count} {pt_reuse})")
    } else {
        String::new()
    };
    let reuse_note_en = if reused_count > 0 {
        format!(" (+{reused_count} reused)")
    } else {
        String::new()
    };
    let pt_new = if targets_to_run.len() == 1 { "modelo" } else { "modelos" };
    let pt_task = if selected_tasks.len() == 1 { "tarefa" } else { "tarefas" };
    let en_new = if targets_to_run.len() == 1 { "model" } else { "models" };
    let en_task = if selected_tasks.len() == 1 { "task" } else { "tasks" };
    let initial = ArenaProgressState {
        running: true,
        run_id: Some(run_id.clone()),
        suite: suite.clone(),
        current_model: targets_to_run.first().map(|t| t.model().to_string()),
        current_task_title: selected_tasks.first().map(|t| t.title.clone()),
        completed_steps: 0,
        total_steps,
        percent: 2,
        status_pt: format!(
            "Iniciando Arena: {} {pt_new} × {} {pt_task}{reuse_note}…",
            targets_to_run.len(),
            selected_tasks.len()
        ),
        status_en: format!(
            "Starting Arena: {} {en_new} × {} {en_task}{reuse_note_en}…",
            targets_to_run.len(),
            selected_tasks.len()
        ),
        last_tps: None,
    };
    if let Ok(mut g) = live_progress().lock() {
        *g = initial.clone();
    }
    let _ = tx.send(json!({"type": "arena_progress", "data": initial}).to_string());

    tokio::spawn(async move {
        // Transfer the RAII guard into the background task so dropping it on completion/panic clears ARENA_RUNNING!
        let _guard = run_guard;

        let run_t0 = Instant::now();
        let run_system_ctx = tokio::task::spawn_blocking(|| capture_system_context(true))
            .await
            .unwrap_or_else(|_| capture_system_context(false));
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(90))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        let mut model_results: Vec<ArenaModelResult> = reused_results;
        let mut completed_steps = 0usize;
        let mut cancelled = false;

        for (mi, target) in targets_to_run.iter().enumerate() {
            if cancel_token.load(Ordering::SeqCst) {
                cancelled = true;
                break;
            }

            // C10-H03: Dispatch strictly by typed target provenance — NEVER re-parsing local
            // Ollama model names (e.g. `codex/gpt-5:high`) as cloud subscription targets!
            let model = target.model().to_string();
            let is_cloud = target.is_cloud();
            let provider_kind = target.provider_kind().to_string();
            let target_ollama_base = match target {
                ArenaResolvedTarget::Local { ollama_base: b, .. } => b.as_str(),
                ArenaResolvedTarget::Cloud { .. } => ollama_base.as_str(),
            };

            let mut warmup_fatal_error: Option<String> = None;
            let model_ctx = if is_cloud {
                None
            } else {
                let ctx = tokio::task::spawn_blocking(|| capture_system_context(true))
                    .await
                    .unwrap_or_else(|_| run_system_ctx.clone());
                if let Ok(mut g) = live_progress().lock() {
                    g.current_model = Some(model.clone());
                    g.current_task_title = Some("Aquecendo VRAM…".into());
                    g.status_pt = format!(
                        "Carregando {model} na GPU ({}/{}) · {}…",
                        mi + 1,
                        targets_to_run.len(),
                        ctx.label_pt
                    );
                    g.status_en = format!(
                        "Loading {model} onto GPU ({}/{}) · {}…",
                        mi + 1,
                        targets_to_run.len(),
                        ctx.label_en
                    );
                }
                let _ = tx.send(json!({"type": "arena_progress", "data": get_progress()}).to_string());
                // C2-H03 + H-04 + C10-M05 + C11-M06 + C12-M05: Participate in the unified GPU
                // residency coordinator during Arena warmup AND propagate guard / IPC persistence
                // errors instead of discarding them!
                match engine.acquire_external_ollama_guard(target_ollama_base, &model).await {
                    Ok(gpu_guard) => {
                        let preload_st = gpu_guard.preload_state;
                        let epoch = gpu_guard.ownership_epoch;
                        let warm_ok = run_single_ollama_prompt(&client, target_ollama_base, &model, "Responda OK.", 8)
                            .await
                            .is_ok();
                        drop(gpu_guard);
                        if warm_ok {
                            if let Err(pe) = engine
                                .record_ollama_load_succeeded(target_ollama_base, &model, preload_st, epoch)
                                .await
                            {
                                warmup_fatal_error = Some(format!(
                                    "Falha ao persistir estado de coordenação da GPU após aquecimento: {pe}"
                                ));
                            }
                        } else if let Err(re) = engine
                            .reconcile_ollama_post_lock_observation(
                                target_ollama_base,
                                &model,
                                preload_st,
                                preload_st,
                                epoch,
                            )
                            .await
                        {
                            tracing::warn!(error = %re, "Falha ao reconciliar ownership IPC após aquecimento abortado na Arena");
                        }
                    }
                    Err(e) => {
                        warmup_fatal_error = Some(e.to_string());
                    }
                }
                Some(ctx)
            };

            let mut outcomes: Vec<ArenaTaskOutcome> = Vec::new();
            let mut total_in_tok = 0u64;
            let mut total_out_tok = 0u64;
            let mut total_cost_usd = 0.0f64;
            let mut resolved_model: Option<String> = None;

            for (ti, task) in selected_tasks.iter().enumerate() {
                if cancel_token.load(Ordering::SeqCst) {
                    cancelled = true;
                    break;
                }
                // C12-M05: If warmup failed GPU guard acquisition or IPC persistence, halt further
                // scored inference for this target and surface the exact error on task outcomes!
                if let Some(ref warm_err) = warmup_fatal_error {
                    outcomes.push(ArenaTaskOutcome {
                        task_id: task.id.clone(),
                        task_title: task.title.clone(),
                        category: task.category.clone(),
                        weight: task.weight,
                        quality_score: 0,
                        speed_score: 0,
                        total_score: 0,
                        passed_checks: 0,
                        total_checks: 1,
                        checks: vec![ArenaCheckResult {
                            label: "Coordenação GPU/VRAM no aquecimento sem erro".into(),
                            passed: false,
                        }],
                        duration_ms: 0,
                        tokens_per_sec: 0.0,
                        output_tokens: 0,
                        output_preview: String::new(),
                        error: Some(warm_err.clone()),
                        correctness_score: 0,
                        compliance_score: 0,
                        resilience_score: 0,
                        efficiency_score: 0,
                        strict_passed: false,
                        verified_by: "error".into(),
                    });
                    completed_steps += 1;
                    continue;
                }

                if let Ok(mut g) = live_progress().lock() {
                    g.current_model = Some(model.clone());
                    g.current_task_title = Some(task.title.clone());
                    g.completed_steps = completed_steps;
                    g.percent = (((completed_steps as f32 / total_steps.max(1) as f32) * 96.0).max(4.0)) as u8;
                    let prefix = if is_cloud { "Testando nuvem" } else { "Testando" };
                    let prefix_en = if is_cloud { "Testing cloud" } else { "Testing" };
                    g.status_pt = format!(
                        "{prefix} {model} ({}/{}) · tarefa {}/{}: {}",
                        mi + 1,
                        targets_to_run.len(),
                        ti + 1,
                        selected_tasks.len(),
                        task.title
                    );
                    g.status_en = format!(
                        "{prefix_en} {model} ({}/{}) · task {}/{}: {}",
                        mi + 1,
                        targets_to_run.len(),
                        ti + 1,
                        selected_tasks.len(),
                        task.title
                    );
                }
                let _ = tx.send(json!({"type": "arena_progress", "data": get_progress()}).to_string());

                let outcome = if is_cloud {
                    let cloud_res = match prepare_arena_cloud_prompt(&task.prompt) {
                        Ok(sanitized_prompt) => {
                            providers::run_arena_cloud_prompt(&run_cfg, &model, &sanitized_prompt).await
                        }
                        Err(e) => Err(e),
                    };
                    match cloud_res {
                        Ok(res) => {
                            total_in_tok += res.input_tokens;
                            total_out_tok += res.output_tokens;
                            total_cost_usd += res.est_cost_usd;
                            if resolved_model.is_none() {
                                resolved_model = res.resolved_model;
                            }
                            if let Ok(mut g) = live_progress().lock() {
                                g.last_tps = Some((res.tokens_per_sec * 10.0).round() / 10.0);
                            }
                            score_arena_output(task, &res.content, res.duration_ms, res.tokens_per_sec, res.output_tokens)
                        }
                        Err(e) => ArenaTaskOutcome {
                            task_id: task.id.clone(),
                            task_title: task.title.clone(),
                            category: task.category.clone(),
                            weight: task.weight,
                            quality_score: 0,
                            speed_score: 0,
                            total_score: 0,
                            passed_checks: 0,
                            total_checks: 1,
                            checks: vec![ArenaCheckResult {
                                label: "Chamada do provedor sem erro".into(),
                                passed: false,
                            }],
                            duration_ms: 0,
                            tokens_per_sec: 0.0,
                            output_tokens: 0,
                            output_preview: String::new(),
                            error: Some(e.to_string()),
                            correctness_score: 0,
                            compliance_score: 0,
                            resilience_score: 0,
                            efficiency_score: 0,
                            strict_passed: false,
                            verified_by: "error".into(),
                        },
                    }
                } else {
                    let max_tok = if crate::arena_verifier::has_dedicated_verifier(&task.id) {
                        900
                    } else {
                        512
                    };
                    // C2-H03 + H-04 + C10-M05 + C11-M06: Hold shared GPU residency read guard across every Arena local benchmark prompt!
                    let arena_res = match engine.acquire_external_ollama_guard(target_ollama_base, &model).await {
                        Ok(gpu_guard) => {
                            let preload_st = gpu_guard.preload_state;
                            let epoch = gpu_guard.ownership_epoch;
                            let r = run_single_ollama_prompt(&client, target_ollama_base, &model, &task.prompt, max_tok).await;
                            drop(gpu_guard);
                            match r {
                                Ok(ok_val) => {
                                    if let Err(pe) = engine
                                        .record_ollama_load_succeeded(target_ollama_base, &model, preload_st, epoch)
                                        .await
                                    {
                                        Err(pe)
                                    } else {
                                        Ok(ok_val)
                                    }
                                }
                                Err(e) => {
                                    if let Err(re) = engine
                                        .reconcile_ollama_post_lock_observation(
                                            target_ollama_base,
                                            &model,
                                            preload_st,
                                            preload_st,
                                            epoch,
                                        )
                                        .await
                                    {
                                        tracing::warn!(error = %re, "Falha ao reconciliar ownership IPC após falha na Arena");
                                    }
                                    Err(e)
                                }
                            }
                        }
                        Err(e) => Err(e),
                    };
                    match arena_res {
                        Ok((text, dur_ms, tps, out_tok)) => {
                            total_out_tok += out_tok;
                            if let Ok(mut g) = live_progress().lock() {
                                g.last_tps = Some((tps * 10.0).round() / 10.0);
                            }
                            score_arena_output(task, &text, dur_ms, tps, out_tok)
                        }
                        Err(e) => ArenaTaskOutcome {
                            task_id: task.id.clone(),
                            task_title: task.title.clone(),
                            category: task.category.clone(),
                            weight: task.weight,
                            quality_score: 0,
                            speed_score: 0,
                            total_score: 0,
                            passed_checks: 0,
                            total_checks: 1,
                            checks: vec![ArenaCheckResult {
                                label: "Execução sem erro".into(),
                                passed: false,
                            }],
                            duration_ms: 0,
                            tokens_per_sec: 0.0,
                            output_tokens: 0,
                            output_preview: String::new(),
                            error: Some(e.to_string()),
                            correctness_score: 0,
                            compliance_score: 0,
                            resilience_score: 0,
                            efficiency_score: 0,
                            strict_passed: false,
                            verified_by: "error".into(),
                        },
                    }
                };

                outcomes.push(outcome);
                completed_steps += 1;
            }

            if !outcomes.is_empty() {
                let weight_sum: f32 = outcomes.iter().map(|o| o.weight as f32).sum::<f32>().max(1.0);
                let overall_score = outcomes
                    .iter()
                    .map(|o| o.total_score as f32 * o.weight as f32)
                    .sum::<f32>()
                    / weight_sum;
                let quality_avg = outcomes
                    .iter()
                    .map(|o| o.quality_score as f32 * o.weight as f32)
                    .sum::<f32>()
                    / weight_sum;
                let correctness_avg = outcomes
                    .iter()
                    .map(|o| o.correctness_score as f32 * o.weight as f32)
                    .sum::<f32>()
                    / weight_sum;
                let compliance_avg = outcomes
                    .iter()
                    .map(|o| o.compliance_score as f32 * o.weight as f32)
                    .sum::<f32>()
                    / weight_sum;
                let resilience_avg = outcomes
                    .iter()
                    .map(|o| o.resilience_score as f32 * o.weight as f32)
                    .sum::<f32>()
                    / weight_sum;
                let efficiency_avg = outcomes
                    .iter()
                    .map(|o| o.efficiency_score as f32 * o.weight as f32)
                    .sum::<f32>()
                    / weight_sum;
                let strict_pass_count = outcomes.iter().filter(|o| o.strict_passed).count();
                let strict_pass_rate_pct = if !outcomes.is_empty() {
                    (strict_pass_count as f32 / outcomes.len() as f32) * 100.0
                } else {
                    0.0
                };
                let tps_vals: Vec<f32> = outcomes
                    .iter()
                    .filter(|o| o.tokens_per_sec > 0.0)
                    .map(|o| o.tokens_per_sec)
                    .collect();
                let speed_avg_tps = if tps_vals.is_empty() {
                    0.0
                } else {
                    tps_vals.iter().sum::<f32>() / tps_vals.len() as f32
                };
                let avg_latency_secs = outcomes.iter().map(|o| o.duration_ms as f32).sum::<f32>()
                    / (outcomes.len() as f32 * 1000.0);
                let checks_passed: usize = outcomes.iter().map(|o| o.passed_checks).sum();
                let checks_total: usize = outcomes.iter().map(|o| o.total_checks).sum();
                let pass_rate_pct = if checks_total > 0 {
                    (checks_passed as f32 / checks_total as f32) * 100.0
                } else {
                    0.0
                };

                let model_endpoint_base = if provider_kind.eq_ignore_ascii_case("local") {
                    Some(ollama_base.clone())
                } else {
                    None
                };
                model_results.push(ArenaModelResult {
                    model: model.clone(),
                    rank: 0,
                    overall_score: (overall_score * 10.0).round() / 10.0,
                    quality_avg: (quality_avg * 10.0).round() / 10.0,
                    speed_avg_tps: (speed_avg_tps * 10.0).round() / 10.0,
                    avg_latency_secs: (avg_latency_secs * 10.0).round() / 10.0,
                    checks_passed,
                    checks_total,
                    pass_rate_pct: (pass_rate_pct * 10.0).round() / 10.0,
                    tasks: outcomes,
                    system_context: model_ctx,
                    tested_at: Some(Utc::now().to_rfc3339()),
                    reused_from_run_id: None,
                    correctness_avg: (correctness_avg * 10.0).round() / 10.0,
                    compliance_avg: (compliance_avg * 10.0).round() / 10.0,
                    resilience_avg: (resilience_avg * 10.0).round() / 10.0,
                    efficiency_avg: (efficiency_avg * 10.0).round() / 10.0,
                    strict_pass_count,
                    strict_pass_rate_pct: (strict_pass_rate_pct * 10.0).round() / 10.0,
                    provider_kind,
                    resolved_model,
                    total_input_tokens: total_in_tok,
                    total_output_tokens: total_out_tok,
                    est_cost_usd: (total_cost_usd * 10000.0).round() / 10000.0,
                    endpoint_base: model_endpoint_base,
                    origin_inferred_legacy: false,
                    legacy_tasks_omitted: false,
                });
            }
        }

        // C13-M11: Rank valid (non-all-error) targets strictly ahead of infrastructure-failed ones,
        // and return `winner_model: None` when every target failed execution/GPU checks!
        model_results.sort_by(|a, b| {
            is_arena_result_all_errors(a)
                .cmp(&is_arena_result_all_errors(b))
                .then_with(|| {
                    b.overall_score
                        .partial_cmp(&a.overall_score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| {
                    b.speed_avg_tps
                        .partial_cmp(&a.speed_avg_tps)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        });
        for (idx, mr) in model_results.iter_mut().enumerate() {
            mr.rank = idx + 1;
        }

        // C14-M07: Cancelled partial runs NEVER elect a winner or enter authoritative recommendations!
        let eligible: Vec<&ArenaModelResult> = if cancelled {
            Vec::new()
        } else {
            model_results
                .iter()
                .filter(|r| !is_arena_result_all_errors(r))
                .collect()
        };
        let winner_model = eligible.first().map(|r| r.model.clone());
        let summary_pt = if cancelled {
            "Execução cancelada — resultados parciais mantidos apenas para diagnóstico (sem vencedor).".to_string()
        } else if let Some(top) = eligible.first() {
            let incr_suffix = if reused_count > 0 {
                let novo_lbl = if fresh_count == 1 { "novo" } else { "novos" };
                let reap_lbl = if reused_count == 1 {
                    "reaproveitado"
                } else {
                    "reaproveitados"
                };
                format!(" ({fresh_count} {novo_lbl} + {reused_count} {reap_lbl})")
            } else {
                String::new()
            };
            if let Some(second) = eligible.get(1) {
                format!(
                    "{} venceu com {:.1}/100 (pass@1: {}/{} · corretude {:.0}% · {:.0} tok/s), à frente de {} ({:.1}/100 · pass@1 {}/{}){incr_suffix}.",
                    top.model,
                    top.overall_score,
                    top.strict_pass_count,
                    top.tasks.len(),
                    top.correctness_avg,
                    top.speed_avg_tps,
                    second.model,
                    second.overall_score,
                    second.strict_pass_count,
                    second.tasks.len()
                )
            } else {
                format!(
                    "{} marcou {:.1}/100 (pass@1: {}/{} · corretude {:.0}% · {:.0} tok/s){incr_suffix}.",
                    top.model,
                    top.overall_score,
                    top.strict_pass_count,
                    top.tasks.len(),
                    top.correctness_avg,
                    top.speed_avg_tps
                )
            }
        } else if !model_results.is_empty() {
            "Nenhum vencedor: todos os alvos falharam por erro de execução/GPU.".to_string()
        } else {
            "Execução cancelada antes de concluir o primeiro modelo.".to_string()
        };

        let summary_en = build_run_summary_en(&model_results, fresh_count, reused_count, cancelled);
        let created_at = Utc::now().to_rfc3339();
        let final_run = ArenaRunResult {
            id: run_id.clone(),
            suite: suite.clone(),
            suite_label_pt: suite_label(&suite).to_string(),
            suite_label_en: suite_label_en(&suite).to_string(),
            models_tested: models,
            tasks_count: selected_tasks.len(),
            winner_model: winner_model.clone(),
            summary_pt: summary_pt.clone(),
            summary_en: summary_en.clone(),
            duration_secs: (run_t0.elapsed().as_secs_f32() * 10.0).round() / 10.0,
            cancelled,
            results: model_results,
            blind_votes: HashMap::new(),
            judge_verdict: None,
            tasks_fingerprint: tasks_fp,
            ollama_base: Some(ollama_base.clone()),
            system_context: Some(run_system_ctx),
            fresh_models_count: fresh_count,
            reused_models_count: reused_count,
            rubric_version: "v2_unified_50_25_15_10".into(),
            mutation_revision: 0,
            created_at: created_at.clone(),
        };

        if let Ok(payload_json) = serde_json::to_string(&final_run) {
            let _ = db.insert_arena_run(
                &run_id,
                &suite,
                winner_model.as_deref(),
                &summary_pt,
                &payload_json,
                &created_at,
            );
        }

        // Refresh catalog Match % & profile advisor with the new Arena measurements!
        crate::warm_cache::evict_prefix("models:");
        crate::warm_cache::evict_prefix("profile:");

        if let Ok(mut g) = live_progress().lock() {
            g.running = false;
            g.completed_steps = completed_steps;
            g.percent = 100;
            g.status_pt = summary_pt;
            g.status_en = summary_en;
        }
        let _ = tx.send(json!({"type": "arena_finished", "data": final_run}).to_string());
    });

    Ok(initial)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arena_scorer_validates_json_checks_and_penalizes_think_leaks() {
        let now = Utc::now().to_rfc3339();
        let task = ArenaTaskRow {
            id: "t1".into(),
            suite: "codigo_tools".into(),
            title: "Strict JSON".into(),
            category: "tool_calling".into(),
            prompt: "Return JSON".into(),
            must_contain: vec!["patch_file".into(), "vitest".into()],
            must_not_contain: vec!["```".into()],
            require_json: true,
            max_words: Some(30),
            weight: 3,
            enabled: true,
            is_builtin: true,
            curated_by: "builtin".into(),
            local_only: false,
            created_at: now.clone(),
            updated_at: now,
        };

        let good = r#"{"action":"patch_file","verify_cmd":"npx vitest run"}"#;
        let ok_res = score_arena_output(&task, good, 1200, 82.0, 22);
        assert_eq!(ok_res.quality_score, 100);
        assert!(ok_res.total_score >= 95);

        let bad = "Thinking Process: let me format...\n```json\n{\"action\":\"patch_file\"}\n```";
        let bad_res = score_arena_output(&task, bad, 14000, 12.0, 40);
        assert!(bad_res.quality_score < 50);
    }

    #[test]
    fn day0_profile_repo_dna_secret_redaction_and_json_extract_work() {
        let redacted = redact_secrets("token=sk-1234567890abcdefghijklmnop email=a@b.com");
        assert!(!redacted.contains("sk-1234567890"));
        assert!(!redacted.contains("a@b.com"));
        assert!(redacted.contains("[REDACTED]"));

        let extracted = extract_json_payload("Here you go:\n```json\n[{\"title\":\"X\"}]\n```").unwrap();
        assert_eq!(extracted[0]["title"], "X");

        let dir = std::env::temp_dir().join(format!("equinox_arena_v2_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("go.mod"), "module demo\ngo 1.23\nrequire github.com/gin-gonic/gin v1.10.0\n").unwrap();
        let sample_go = (0..18).map(|i| format!("// line {i}\nfunc fn{i}() int {{ return {i} }}")).collect::<Vec<_>>().join("\n");
        std::fs::write(dir.join("main.go"), sample_go).unwrap();

        let dna = scan_repo_dna(&dir.to_string_lossy()).unwrap();
        assert!(dna.languages.contains(&"Go".to_string()));
        assert!(dna.frameworks.contains(&"Gin".to_string()));
        assert!(!dna.sample_snippets.is_empty());

        let db = Db::open(&dir.join("test.db")).unwrap();
        let tasks = generate_profile_suite_inner(
            &db,
            &ProfileSuiteReq {
                role: "backend".into(),
                stack: "go".into(),
                language: "pt".into(),
                repo_path: Some(dir.to_string_lossy().into_owned()),
                include_replay: false,
            },
            false,
        )
        .unwrap();
        assert!(tasks.len() >= 3);
        assert!(tasks.iter().any(|t| t.curated_by == "repo_dna"));
        assert!(tasks.iter().any(|t| t.title.contains("Go")));

        // Frontier MCP curation roundtrip
        let (tx, _) = broadcast::channel::<String>(8);
        let curated = curate_tasks_from_frontier(
            &db,
            &tx,
            "claude",
            true,
            vec![UpsertArenaTaskReq {
                id: None,
                suite: None,
                title: "Claude Custom Task".into(),
                category: "coding".into(),
                prompt: "Write clean code".into(),
                must_contain: vec!["fn".into()],
                must_not_contain: vec![],
                require_json: false,
                max_words: Some(80),
                weight: Some(3),
                enabled: Some(true),
                curated_by: None,
            }],
        )
        .unwrap();
        assert_eq!(curated.len(), 1);
        assert_eq!(curated[0].curated_by, "claude");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn incremental_reuse_fingerprint_and_system_context_work() {
        let now = Utc::now().to_rfc3339();
        let t1 = ArenaTaskRow {
            id: "t1".into(),
            suite: "codigo_tools".into(),
            title: "Task 1".into(),
            category: "coding".into(),
            prompt: "Write a clean function".into(),
            must_contain: vec![],
            must_not_contain: vec![],
            require_json: false,
            max_words: None,
            weight: 2,
            enabled: true,
            is_builtin: true,
            curated_by: "builtin".into(),
            local_only: false,
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        let fp1 = compute_tasks_fingerprint(&[t1.clone()]);
        let mut t1_edited = t1.clone();
        t1_edited.prompt = "Write a different prompt".into();
        let fp2 = compute_tasks_fingerprint(&[t1_edited.clone()]);
        assert_ne!(fp1, fp2);

        let sys_ctx = capture_system_context(false);
        assert!(sys_ctx.ram_total_gb > 0.0);
        assert!(!sys_ctx.label_pt.is_empty());

        let run = ArenaRunResult {
            id: "arn_prev".into(),
            suite: "codigo_tools".into(),
            suite_label_pt: "Código".into(),
            suite_label_en: "Code".into(),
            models_tested: vec!["qwen3.5:9b".into()],
            tasks_count: 1,
            winner_model: Some("qwen3.5:9b".into()),
            summary_pt: "ok".into(),
            summary_en: "ok".into(),
            duration_secs: 4.2,
            cancelled: false,
            results: vec![ArenaModelResult {
                model: "qwen3.5:9b".into(),
                rank: 1,
                overall_score: 94.0,
                quality_avg: 94.0,
                speed_avg_tps: 78.0,
                avg_latency_secs: 0.6,
                checks_passed: 4,
                checks_total: 4,
                pass_rate_pct: 100.0,
                tasks: vec![ArenaTaskOutcome {
                    task_id: "t1".into(),
                    task_title: "Task 1".into(),
                    category: "coding".into(),
                    weight: 2,
                    quality_score: 94,
                    speed_score: 94,
                    total_score: 94,
                    passed_checks: 4,
                    total_checks: 4,
                    checks: vec![],
                    duration_ms: 600,
                    tokens_per_sec: 78.0,
                    output_tokens: 40,
                    output_preview: "ok".into(),
                    error: None,
                    correctness_score: 95,
                    compliance_score: 95,
                    resilience_score: 95,
                    efficiency_score: 90,
                    strict_passed: true,
                    verified_by: "static_rubric".into(),
                }],
                system_context: Some(sys_ctx.clone()),
                tested_at: Some(now.clone()),
                reused_from_run_id: None,
                correctness_avg: 95.0,
                compliance_avg: 95.0,
                resilience_avg: 95.0,
                efficiency_avg: 90.0,
                strict_pass_count: 1,
                strict_pass_rate_pct: 100.0,
                provider_kind: "local".into(),
                resolved_model: None,
                total_input_tokens: 0,
                total_output_tokens: 40,
                est_cost_usd: 0.0,
                endpoint_base: Some("http://127.0.0.1:11434".into()),
                origin_inferred_legacy: false,
                legacy_tasks_omitted: false,
            }],
            blind_votes: HashMap::new(),
            judge_verdict: None,
            tasks_fingerprint: fp1.clone(),
            ollama_base: Some("http://127.0.0.1:11434".into()),
            system_context: Some(sys_ctx),
            fresh_models_count: 1,
            reused_models_count: 0,
            rubric_version: "v2_unified_50_25_15_10".into(),
            mutation_revision: 0,
            created_at: now,
        };

        let reusable = find_reusable_model_results(
            &[run.clone()],
            "codigo_tools",
            &[t1.clone()],
            &fp1,
            "http://127.0.0.1:11434",
        );
        assert!(reusable.contains_key("qwen3.5:9b"));
        assert_eq!(reusable.get("qwen3.5:9b").unwrap().1, "arn_prev");

        // F-M04: Switching to a different Ollama origin (or case-different gateway prefix) MUST NOT reuse
        // local results from another server!
        let reusable_other_origin = find_reusable_model_results(
            &[run.clone()],
            "codigo_tools",
            &[t1.clone()],
            &fp1,
            "http://127.0.0.1:18080/Team",
        );
        assert!(
            !reusable_other_origin.contains_key("qwen3.5:9b"),
            "F-M04: Local result from :11434 MUST NOT be reused on /Team origin!"
        );

        let mut run_team_upper = run.clone();
        run_team_upper.id = "arn_team_upper".into();
        run_team_upper.ollama_base = Some("http://127.0.0.1:18080/Team".into());
        run_team_upper.results[0].endpoint_base = Some("http://127.0.0.1:18080/Team".into());
        assert!(
            find_reusable_model_results(
                &[run_team_upper.clone()],
                "codigo_tools",
                &[t1.clone()],
                &fp1,
                "http://127.0.0.1:18080/Team",
            )
            .contains_key("qwen3.5:9b"),
            "F-M04: Matching canonical origin SHOULD reuse!"
        );
        assert!(
            !find_reusable_model_results(
                &[run_team_upper],
                "codigo_tools",
                &[t1.clone()],
                &fp1,
                "http://127.0.0.1:18080/team",
            )
            .contains_key("qwen3.5:9b"),
            "F-M04: Case-different gateway prefix `/team` MUST NOT reuse `/Team` result!"
        );

        // F-M04: Edited task prompt or must_contain checks (same task_id, different non-empty fingerprint)
        // MUST NOT fall through to task-ID equality!
        let mut t1_edited = t1.clone();
        t1_edited.prompt = "Return {\"ok\":true,\"v\":2}".into();
        let fp_edited_prompt = compute_tasks_fingerprint(&[t1_edited.clone()]);
        assert_ne!(fp1, fp_edited_prompt);
        assert!(
            !find_reusable_model_results(
                &[run.clone()],
                "codigo_tools",
                &[t1_edited],
                &fp_edited_prompt,
                "http://127.0.0.1:11434",
            )
            .contains_key("qwen3.5:9b"),
            "F-M04: Non-empty mismatched fingerprint MUST NOT reuse via task-ID fallback!"
        );
        let mut t1_edited_checks = t1.clone();
        t1_edited_checks.must_contain = vec!["\"strict\"".into()];
        let fp_edited_checks = compute_tasks_fingerprint(&[t1_edited_checks.clone()]);
        assert_ne!(fp1, fp_edited_checks);
        assert!(
            !find_reusable_model_results(
                &[run.clone()],
                "codigo_tools",
                &[t1_edited_checks],
                &fp_edited_checks,
                "http://127.0.0.1:11434",
            )
            .contains_key("qwen3.5:9b"),
            "F-M04: Editing must_contain MUST change fingerprint and block stale reuse!"
        );

        // F-M04: Genuinely legacy run (`tasks_fingerprint == ""`, `ollama_base == None`) still reuses
        // on matching task IDs strictly for the default `:11434` origin (never on a custom origin!),
        // AND a custom-origin `/Team` record with empty `tasks_fingerprint` MUST NEVER reuse via ID fallback!
        let mut custom_empty_fp = run.clone();
        custom_empty_fp.tasks_fingerprint.clear();
        custom_empty_fp.ollama_base = Some("http://127.0.0.1:18080/Team".into());
        custom_empty_fp.results[0].endpoint_base = Some("http://127.0.0.1:18080/Team".into());
        assert!(
            !find_reusable_model_results(
                &[custom_empty_fp],
                "codigo_tools",
                &[t1.clone()],
                &fp_edited_prompt,
                "http://127.0.0.1:18080/Team",
            )
            .contains_key("qwen3.5:9b"),
            "F-M04: Empty-fingerprint record on custom `/Team` endpoint MUST NEVER reuse via legacy ID fallback!"
        );

        let mut legacy_run = run;
        legacy_run.tasks_fingerprint.clear();
        legacy_run.ollama_base = None;
        legacy_run.results[0].endpoint_base = None;
        assert!(
            find_reusable_model_results(
                &[legacy_run.clone()],
                "codigo_tools",
                &[t1.clone()],
                &fp1,
                "http://127.0.0.1:11434",
            )
            .contains_key("qwen3.5:9b")
        );
        assert!(
            !find_reusable_model_results(
                &[legacy_run],
                "codigo_tools",
                &[t1.clone()],
                &fp1,
                "http://127.0.0.1:18080/Team",
            )
            .contains_key("qwen3.5:9b")
        );

        // Cycle 11 C10-M07: Legacy unfingerprinted cloud result (`claude/opus`) MUST NEVER reuse when prompt changes!
        let mut legacy_cloud_run = ArenaRunResult {
            id: "arn_legacy_cloud".into(),
            suite: "codigo_tools".into(),
            suite_label_pt: "Código".into(),
            suite_label_en: "Code".into(),
            models_tested: vec!["claude/opus".into()],
            tasks_count: 1,
            winner_model: Some("claude/opus".into()),
            summary_pt: "ok".into(),
            summary_en: "ok".into(),
            duration_secs: 2.0,
            cancelled: false,
            results: vec![ArenaModelResult {
                model: "claude/opus".into(),
                rank: 1,
                overall_score: 95.0,
                quality_avg: 95.0,
                speed_avg_tps: 40.0,
                avg_latency_secs: 2.0,
                checks_passed: 1,
                checks_total: 1,
                pass_rate_pct: 100.0,
                tasks: vec![ArenaTaskOutcome {
                    task_id: "t1".into(),
                    task_title: "JSON".into(),
                    category: "json".into(),
                    weight: 2,
                    quality_score: 95,
                    speed_score: 95,
                    total_score: 95,
                    passed_checks: 1,
                    total_checks: 1,
                    checks: vec![],
                    duration_ms: 2000,
                    tokens_per_sec: 40.0,
                    output_tokens: 40,
                    output_preview: "{}".into(),
                    error: None,
                    correctness_score: 95,
                    compliance_score: 95,
                    resilience_score: 95,
                    efficiency_score: 95,
                    strict_passed: true,
                    verified_by: "json".into(),
                }],
                system_context: None,
                tested_at: None,
                reused_from_run_id: None,
                correctness_avg: 95.0,
                compliance_avg: 95.0,
                resilience_avg: 95.0,
                efficiency_avg: 95.0,
                strict_pass_count: 1,
                strict_pass_rate_pct: 100.0,
                provider_kind: "claude".into(),
                resolved_model: None,
                total_input_tokens: 10,
                total_output_tokens: 40,
                est_cost_usd: 0.01,
                endpoint_base: None,
                origin_inferred_legacy: false,
                legacy_tasks_omitted: false,
            }],
            blind_votes: HashMap::new(),
            judge_verdict: None,
            tasks_fingerprint: String::new(),
            ollama_base: None,
            system_context: None,
            fresh_models_count: 1,
            reused_models_count: 0,
            rubric_version: "v2".into(),
            mutation_revision: 0,
            created_at: "2026-12-01T00:00:00Z".into(),
        };
        assert!(
            find_reusable_model_results_typed(
                &[legacy_cloud_run.clone()],
                "codigo_tools",
                &[t1.clone()],
                &fp_edited_prompt,
                "http://127.0.0.1:11434",
            )
            .is_empty(),
            "C10-M07: Legacy cloud result with empty fingerprint MUST NOT be reused!"
        );
        legacy_cloud_run.tasks_fingerprint = fp1.clone();
        assert!(
            find_reusable_model_results_typed(
                &[legacy_cloud_run],
                "codigo_tools",
                &[t1],
                &fp1,
                "http://127.0.0.1:11434",
            )
            .contains_key(&(true, "claude/opus".into())),
            "C10-M07: Fingerprinted cloud result with matching fingerprint SHOULD reuse!"
        );
    }

    #[tokio::test]
    async fn c10_h03_m06_m09_arena_typed_targets_and_raii_running_guard() {
        let installed = vec!["codex/gpt-5:high".to_string(), "qwen3.5:9b".to_string()];

        // 1) C10-H03: Empty default discovery keeps STRICT `Local` provenance even for `codex/gpt-5:high`!
        let auto_req = StartArenaRunReq {
            suite: Some("codigo_tools".into()),
            models: vec![],
            targets: vec![],
            ollama_endpoint: None,
            task_ids: vec![],
            skip_tested: false,
            allow_external_personal_tasks: false,
        };
        let auto_resolved = resolve_arena_targets(&auto_req, &installed, "http://127.0.0.1:11434").unwrap();
        assert_eq!(auto_resolved.len(), 2);
        assert!(
            auto_resolved.iter().all(|t| !t.is_cloud()),
            "C10-H03: Auto-discovered Ollama models MUST NEVER be classified as cloud targets! got={auto_resolved:?}"
        );

        // 2) C10-H03: Explicit typed `local` target keeps `Local` provenance!
        let typed_local = StartArenaRunReq {
            suite: Some("codigo_tools".into()),
            models: vec![],
            targets: vec![ArenaTargetSpec {
                kind: "local".into(),
                model: "codex/gpt-5:high".into(),
                endpoint: Some("http://127.0.0.1:11434/v1".into()),
            }],
            ollama_endpoint: Some("http://127.0.0.1:11434/v1".into()),
            task_ids: vec![],
            skip_tested: false,
            allow_external_personal_tasks: false,
        };
        let r_local = resolve_arena_targets(&typed_local, &installed, "http://127.0.0.1:11434").unwrap();
        assert_eq!(
            r_local,
            vec![ArenaResolvedTarget::Local {
                model: "codex/gpt-5:high".into(),
                ollama_base: "http://127.0.0.1:11434".into(),
            }]
        );

        // 3) C10-H03: Legacy untyped `models: ["codex/gpt-5:high"]` colliding with installed local inventory is REJECTED as ambiguous!
        let ambig_req = StartArenaRunReq {
            suite: Some("codigo_tools".into()),
            models: vec!["codex/gpt-5:high".into()],
            targets: vec![],
            ollama_endpoint: None,
            task_ids: vec![],
            skip_tested: false,
            allow_external_personal_tasks: false,
        };
        let ambig_err = resolve_arena_targets(&ambig_req, &installed, "http://127.0.0.1:11434")
            .unwrap_err()
            .to_string();
        assert!(
            ambig_err.to_ascii_lowercase().contains("ambíguo") || ambig_err.contains("targets"),
            "C10-H03: Ambiguous untyped model matching both local inventory & cloud prefix MUST be rejected! got: {ambig_err}"
        );

        // 4) C10-M06: Endpoint mismatch between overview selection (`/Team/v1`) and active (`/Other/v1`) is REJECTED!
        let mismatch_req = StartArenaRunReq {
            suite: Some("codigo_tools".into()),
            models: vec![],
            targets: vec![ArenaTargetSpec {
                kind: "local".into(),
                model: "qwen3.5:9b".into(),
                endpoint: Some("http://127.0.0.1:18080/Team/v1".into()),
            }],
            ollama_endpoint: Some("http://127.0.0.1:18080/Team/v1".into()),
            task_ids: vec![],
            skip_tested: false,
            allow_external_personal_tasks: false,
        };
        assert!(
            resolve_arena_targets(&mismatch_req, &installed, "http://127.0.0.1:18080/Other").is_err(),
            "C10-M06: Endpoint mismatch between Arena request and active gateway MUST fail closed!"
        );

        // 5) C10-M09: SQLite error during `start_arena_run_with_config` MUST release `ARENA_RUNNING` via RAII guard!
        let dir = std::env::temp_dir().join(format!("equinox_c11_m09_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("broken_arena.db");
        let db = Db::open(&db_path).unwrap();
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute("DROP TABLE arena_tasks", []).unwrap();
        }
        let cfg = EquinoxConfig::default();
        let eng = crate::llm::LocalEngineManager::new_for_test(&cfg.local_engine, Some(16_384), None);
        let (tx, _) = broadcast::channel::<String>(8);
        let res = start_arena_run_with_config(db, cfg, eng, tx, auto_req).await;
        assert!(res.is_err(), "Expected DB error after dropping arena_tasks table");
        assert!(
            !ARENA_RUNNING.load(Ordering::SeqCst),
            "C10-M09: RAII guard MUST reset ARENA_RUNNING to false on initialization DB error!"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn h07a_arena_blocks_remote_ollama_origin() {
        let mut remote_le = crate::config::EquinoxConfig::default().local_engine;
        remote_le.mode = "external".into();
        remote_le.endpoint = "https://inference.example:11434/v1".into();
        assert_eq!(
            resolve_arena_local_ollama_base(&remote_le),
            "http://127.0.0.1:11434",
            "H-07A: Local Arena MUST NEVER derive a remote HTTPS origin even on port 11434!"
        );

        let mut custom_loop = crate::config::EquinoxConfig::default().local_engine;
        custom_loop.set_primary_endpoint_with_backend(
            "http://127.0.0.1:11435/v1".into(),
            Some("auto"),
            Some("ollama"),
        );
        assert_eq!(
            resolve_arena_local_ollama_base(&custom_loop),
            "http://127.0.0.1:11435",
            "H-07A: Validated loopback custom-port Ollama should stay consistent for discovery & execution!"
        );

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap();
        let err = run_single_ollama_prompt(&client, "https://inference.example:11434", "m", "secret", 16)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("não-loopback"),
            "H-07A: run_single_ollama_prompt MUST reject non-loopback origin! got: {err}"
        );

        // Cycle 8 H2: Local Arena co-design AND local semantic judge MUST enforce strict loopback-only
        // execution and reject a remote HTTPS primary backend with ZERO outbound transmission!
        {
            let db_path = std::env::temp_dir().join(format!(
                "equinox_c8_arena_h2_{}.db",
                uuid::Uuid::new_v4()
            ));
            let db = Db::open(&db_path).unwrap();
            let mut remote_cfg = EquinoxConfig::default();
            remote_cfg.local_engine.mode = "external".into();
            remote_cfg.local_engine.endpoint = "https://remote-llm.example/v1".into();
            remote_cfg.local_engine.model = "remote-coder".into();
            let engine = crate::llm::LocalEngineManager::new_for_test(
                &remote_cfg.local_engine,
                Some(16_384),
                None,
            );
            let (tx, _) = broadcast::channel::<String>(8);

            let codesign_err = co_design_suite_with_ai(
                &db,
                &remote_cfg,
                &engine,
                &tx,
                CoDesignReq {
                    architect: "local".into(),
                    repo_path: None,
                    omit_repo: false,
                    focus_note: Some("private secret test".into()),
                    language: "en".into(),
                },
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                codesign_err.to_ascii_lowercase().contains("loopback")
                    || codesign_err.contains("--local-only")
                    || codesign_err.contains("remoto"),
                "H2: Local Arena co-design MUST block remote HTTPS primary! got: {codesign_err}"
            );

            // Seed a completed Arena run and attempt `judge_arena_run(..., "local")` on remote primary:
            let now = chrono::Utc::now().to_rfc3339();
            let sample_run = ArenaRunResult {
                id: "arn_h2_judge".into(),
                suite: "codigo_tools".into(),
                suite_label_pt: "Código & Tools".into(),
                suite_label_en: "Code & Tools".into(),
                models_tested: vec!["qwen3.5:9b".into()],
                tasks_count: 1,
                winner_model: Some("qwen3.5:9b".into()),
                summary_pt: "ok".into(),
                summary_en: "ok".into(),
                duration_secs: 1.0,
                cancelled: false,
                results: vec![ArenaModelResult {
                    model: "qwen3.5:9b".into(),
                    rank: 1,
                    overall_score: 80.0,
                    quality_avg: 80.0,
                    speed_avg_tps: 40.0,
                    avg_latency_secs: 1.0,
                    checks_passed: 1,
                    checks_total: 1,
                    pass_rate_pct: 100.0,
                    tasks: vec![ArenaTaskOutcome {
                        task_id: "t1".into(),
                        task_title: "Private Task".into(),
                        category: "coding".into(),
                        weight: 1,
                        quality_score: 80,
                        speed_score: 80,
                        total_score: 80,
                        passed_checks: 1,
                        total_checks: 1,
                        checks: vec![],
                        duration_ms: 1000,
                        tokens_per_sec: 40.0,
                        output_tokens: 50,
                        output_preview: "private repo output".into(),
                        error: None,
                        correctness_score: 80,
                        compliance_score: 80,
                        resilience_score: 80,
                        efficiency_score: 80,
                        strict_passed: true,
                        verified_by: "static_rubric".into(),
                    }],
                    system_context: None,
                    tested_at: Some(now.clone()),
                    reused_from_run_id: None,
                    correctness_avg: 80.0,
                    compliance_avg: 80.0,
                    resilience_avg: 80.0,
                    efficiency_avg: 80.0,
                    strict_pass_count: 1,
                    strict_pass_rate_pct: 100.0,
                    provider_kind: "local".into(),
                    resolved_model: None,
                    total_input_tokens: 100,
                    total_output_tokens: 50,
                    est_cost_usd: 0.0,
                    endpoint_base: None,
                    origin_inferred_legacy: false,
                    legacy_tasks_omitted: false,
                }],
                blind_votes: HashMap::new(),
                judge_verdict: None,
                tasks_fingerprint: "fp".into(),
                ollama_base: None,
                system_context: None,
                fresh_models_count: 1,
                reused_models_count: 0,
                rubric_version: "v2".into(),
                mutation_revision: 0,
                created_at: now.clone(),
            };
            db.insert_arena_run(
                &sample_run.id,
                &sample_run.suite,
                sample_run.winner_model.as_deref(),
                &sample_run.summary_pt,
                &serde_json::to_string(&sample_run).unwrap(),
                &now,
            )
            .unwrap();
            let judge_err = judge_arena_run(&db, &remote_cfg, &engine, "arn_h2_judge", "local")
                .await
                .unwrap_err()
                .to_string();
            assert!(
                judge_err.to_ascii_lowercase().contains("loopback")
                    || judge_err.contains("--local-only")
                    || judge_err.contains("remoto"),
                "H2: Local Arena semantic judge MUST block remote HTTPS primary! got: {judge_err}"
            );
            drop(db);
            let _ = std::fs::remove_file(&db_path);
        }

        // Cycle 8 M5: Arena overview discovers from configured custom-port Ollama AND explicit local
        // selection validation rejects models missing from that exact server!
        {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let body = r#"{"models":[{"name":"custom-port-coder:7b"}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            let db_path = std::env::temp_dir().join(format!(
                "equinox_c8_arena_m5_{}.db",
                uuid::Uuid::new_v4()
            ));
            let db = Db::open(&db_path).unwrap();
            let mut custom_cfg = EquinoxConfig::default();
            custom_cfg.local_engine.set_primary_endpoint_with_backend(
                format!("http://{addr}/v1"),
                Some("auto"),
                Some("ollama"),
            );
            let ov = get_arena_overview(&db, &custom_cfg).await;
            assert_eq!(
                ov.installed_models,
                vec!["custom-port-coder:7b".to_string()],
                "M5: Arena overview MUST discover models from configured custom-port Ollama!"
            );
            let ok_sel = validate_arena_requested_models(
                &["custom-port-coder:7b".into(), "claude/opus".into()],
                &ov.installed_models,
                &format!("http://{addr}"),
            )
            .unwrap();
            assert_eq!(ok_sel.len(), 2);
            let err_sel = validate_arena_requested_models(
                &["model-only-on-default-11434:9b".into()],
                &ov.installed_models,
                &format!("http://{addr}"),
            )
            .unwrap_err()
            .to_string();
            assert!(
                err_sel.contains("model-only-on-default-11434:9b"),
                "M5: Explicit local model absent from execution server MUST be rejected! got: {err_sel}"
            );
            srv.abort();
            drop(db);
            let _ = std::fs::remove_file(&db_path);
        }

        // Cycle 12 Regressions: C11-H01, C11-M08, C11-M10, C11-L03
        {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            // 1) C11-H01: Ollama `/api/tags` returning HTTP 401 MUST FAIL CLOSED for BOTH legacy
            //    untyped `models: ["codex/gpt-5:high"]` AND typed local MCP targets — ZERO cloud escape!
            let listener_401 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr_401 = listener_401.local_addr().unwrap();
            let srv_401 = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener_401.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let _ = sock
                            .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
                            .await;
                    });
                }
            });
            let dir = std::env::temp_dir().join(format!("equinox_c12_arena_{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let db = Db::open(&dir.join("arena_c12.db")).unwrap();
            let mut fail_cfg = EquinoxConfig::default();
            fail_cfg.local_engine.set_primary_endpoint_with_backend(
                format!("http://{addr_401}/v1"),
                Some("auto"),
                Some("ollama"),
            );
            let eng = crate::llm::LocalEngineManager::new_for_test(
                &fail_cfg.local_engine,
                Some(16_384),
                None,
            );
            let (tx, _) = broadcast::channel::<String>(8);

            // Legacy untyped request with cloud-shaped local model name:
            let legacy_err = start_arena_run_with_config(
                db.clone(),
                fail_cfg.clone(),
                eng.clone(),
                tx.clone(),
                StartArenaRunReq {
                    suite: Some("codigo_tools".into()),
                    models: vec!["codex/gpt-5:high".into()],
                    targets: vec![],
                    ollama_endpoint: None,
                    task_ids: vec![],
                    skip_tested: false,
                    allow_external_personal_tasks: false,
                },
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                legacy_err.contains("fail-closed") || legacy_err.contains("/api/tags"),
                "C11-H01: Legacy untyped Arena request MUST fail closed when /api/tags returns 401! got: {legacy_err}"
            );
            assert!(!ARENA_RUNNING.load(Ordering::SeqCst));

            // MCP-style explicit local target with cloud-shaped model name:
            let mcp_local_err = start_arena_run_with_config(
                db.clone(),
                fail_cfg.clone(),
                eng.clone(),
                tx.clone(),
                StartArenaRunReq {
                    suite: Some("codigo_tools".into()),
                    models: vec![],
                    targets: vec![ArenaTargetSpec {
                        kind: "local".into(),
                        model: "codex/gpt-5:high".into(),
                        endpoint: None,
                    }],
                    ollama_endpoint: None,
                    task_ids: vec![],
                    skip_tested: false,
                    allow_external_personal_tasks: false,
                },
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                mcp_local_err.contains("fail-closed") || mcp_local_err.contains("/api/tags"),
                "C11-H01: Typed local MCP Arena request MUST fail closed when /api/tags returns 401! got: {mcp_local_err}"
            );
            srv_401.abort();

            // 2) C11-M08: Same-name local + cloud competitors MUST keep distinct keys in blind voting & judging!
            let now = Utc::now().to_rfc3339();
            let mk_mr = |provider_kind: &str, ep: Option<String>, inferred: bool| ArenaModelResult {
                model: "codex/gpt-5:high".into(),
                rank: 1,
                overall_score: 88.0,
                quality_avg: 88.0,
                speed_avg_tps: 40.0,
                avg_latency_secs: 1.0,
                checks_passed: 1,
                checks_total: 1,
                pass_rate_pct: 100.0,
                tasks: vec![ArenaTaskOutcome {
                    task_id: "t1".into(),
                    task_title: "Task 1".into(),
                    category: "coding".into(),
                    weight: 1,
                    quality_score: 88,
                    speed_score: 88,
                    total_score: 88,
                    passed_checks: 1,
                    total_checks: 1,
                    checks: vec![],
                    duration_ms: 500,
                    tokens_per_sec: 40.0,
                    output_tokens: 40,
                    output_preview: "ok".into(),
                    error: None,
                    correctness_score: 88,
                    compliance_score: 88,
                    resilience_score: 88,
                    efficiency_score: 88,
                    strict_passed: true,
                    verified_by: "static_rubric".into(),
                }],
                system_context: None,
                tested_at: Some(now.clone()),
                reused_from_run_id: None,
                correctness_avg: 88.0,
                compliance_avg: 88.0,
                resilience_avg: 88.0,
                efficiency_avg: 88.0,
                strict_pass_count: 1,
                strict_pass_rate_pct: 100.0,
                provider_kind: provider_kind.into(),
                resolved_model: None,
                total_input_tokens: 0,
                total_output_tokens: 40,
                est_cost_usd: 0.0,
                endpoint_base: ep,
                origin_inferred_legacy: inferred,
                legacy_tasks_omitted: false,
            };
            let local_mr = mk_mr("local", Some("http://127.0.0.1:11434".into()), false);
            let cloud_mr = mk_mr("codex", None, false);
            let local_key = arena_model_result_key(&local_mr, Some("http://127.0.0.1:11434"));
            let cloud_key = arena_model_result_key(&cloud_mr, Some("http://127.0.0.1:11434"));
            assert_eq!(local_key, "local:http://127.0.0.1:11434/v1:codex/gpt-5:high");
            assert_eq!(cloud_key, "cloud:codex:codex/gpt-5:high");
            assert_ne!(local_key, cloud_key);

            let collision_run = ArenaRunResult {
                id: "arn_c12_m08".into(),
                suite: "codigo_tools".into(),
                suite_label_pt: "Código & Tools".into(),
                suite_label_en: "Code & Tools".into(),
                models_tested: vec!["codex/gpt-5:high".into(), "codex/gpt-5:high".into()],
                tasks_count: 1,
                winner_model: Some("codex/gpt-5:high".into()),
                summary_pt: "ok".into(),
                summary_en: "ok".into(),
                duration_secs: 1.0,
                cancelled: false,
                results: vec![local_mr, cloud_mr],
                blind_votes: HashMap::new(),
                judge_verdict: None,
                tasks_fingerprint: "fp_m08".into(),
                ollama_base: Some("http://127.0.0.1:11434".into()),
                system_context: None,
                fresh_models_count: 2,
                reused_models_count: 0,
                rubric_version: "v2".into(),
                mutation_revision: 0,
                created_at: now.clone(),
            };
            db.insert_arena_run(
                &collision_run.id,
                &collision_run.suite,
                collision_run.winner_model.as_deref(),
                &collision_run.summary_pt,
                &serde_json::to_string(&collision_run).unwrap(),
                &now,
            )
            .unwrap();
            // Bare ambiguous vote MUST be rejected!
            let ambig_vote = record_blind_vote(&db, "arn_c12_m08", "t1", "codex/gpt-5:high");
            assert!(
                ambig_vote.is_err(),
                "C11-M08: Ambiguous bare vote for colliding local & cloud model name MUST be rejected!"
            );
            // Typed vote persists cleanly under exact typed key!
            let voted = record_blind_vote(&db, "arn_c12_m08", "t1", &local_key).unwrap();
            assert_eq!(voted.blind_votes.get("t1").map(String::as_str), Some(local_key.as_str()));

            // Judge map parser rejects ambiguous bare keys and preserves distinct typed scores!
            let judge_val = json!({
                "model_scores": {
                    local_key.clone(): 91.0,
                    cloud_key.clone(): 77.0,
                    "codex/gpt-5:high": 50.0
                },
                "model_notes": {
                    local_key.clone(): "local note",
                    cloud_key.clone(): "cloud note"
                }
            });
            let (j_scores, j_notes) = parse_judge_maps_typed(&voted, &judge_val, None);
            assert_eq!(j_scores.get(&local_key).copied(), Some(91.0));
            assert_eq!(j_scores.get(&cloud_key).copied(), Some(77.0));
            assert_eq!(j_scores.len(), 2);
            assert_eq!(j_notes.get(&local_key).map(String::as_str), Some("local note"));
            assert_eq!(j_notes.get(&cloud_key).map(String::as_str), Some("cloud note"));

            // 3) C11-M10: Reusing an unknown-origin legacy local result MUST preserve `endpoint_base: None`
            //    and set `origin_inferred_legacy: true` instead of fabricating `http://127.0.0.1:11434`!
            let legacy_task = ArenaTaskRow {
                id: "t_leg".into(),
                suite: "codigo_tools".into(),
                title: "Legacy".into(),
                category: "coding".into(),
                prompt: "p".into(),
                must_contain: vec![],
                must_not_contain: vec![],
                require_json: false,
                max_words: None,
                weight: 1,
                enabled: true,
                is_builtin: true,
                curated_by: "builtin".into(),
            local_only: false,
                created_at: now.clone(),
                updated_at: now.clone(),
            };
            let mut leg_mr = mk_mr("local", None, false);
            leg_mr.model = "legacy-local:7b".into();
            leg_mr.tasks = vec![ArenaTaskOutcome {
                task_id: "t_leg".into(),
                task_title: "Legacy".into(),
                category: "coding".into(),
                weight: 1,
                quality_score: 80,
                speed_score: 80,
                total_score: 80,
                passed_checks: 1,
                total_checks: 1,
                checks: vec![],
                duration_ms: 500,
                tokens_per_sec: 40.0,
                output_tokens: 30,
                output_preview: "ok".into(),
                error: None,
                correctness_score: 80,
                compliance_score: 80,
                resilience_score: 80,
                efficiency_score: 80,
                strict_passed: true,
                verified_by: "static_rubric".into(),
            }];
            let legacy_run = ArenaRunResult {
                id: "arn_legacy_unknown".into(),
                suite: "codigo_tools".into(),
                suite_label_pt: "Código & Tools".into(),
                suite_label_en: "Code & Tools".into(),
                models_tested: vec!["legacy-local:7b".into()],
                tasks_count: 1,
                winner_model: Some("legacy-local:7b".into()),
                summary_pt: "ok".into(),
                summary_en: "ok".into(),
                duration_secs: 1.0,
                cancelled: false,
                results: vec![leg_mr],
                blind_votes: HashMap::new(),
                judge_verdict: None,
                tasks_fingerprint: String::new(),
                ollama_base: None,
                system_context: None,
                fresh_models_count: 1,
                reused_models_count: 0,
                rubric_version: "v1".into(),
                mutation_revision: 0,
                created_at: now.clone(),
            };
            let reusable = find_reusable_model_results_typed(
                &[legacy_run],
                "codigo_tools",
                &[legacy_task],
                "fp_new",
                "http://127.0.0.1:11434",
            );
            let (reused_mr, _, _) = reusable
                .get(&(false, "legacy-local:7b".into()))
                .expect("legacy default-origin local result should be reusable on 127.0.0.1:11434");
            assert!(
                reused_mr.endpoint_base.is_none(),
                "C11-M10: Reused unknown-origin legacy result MUST NOT fabricate endpoint_base!"
            );
            assert!(
                reused_mr.origin_inferred_legacy,
                "C11-M10: Reused unknown-origin legacy result MUST carry origin_inferred_legacy=true!"
            );
            // Even when placed inside a new mixed run that has `run.ollama_base = Some("http://127.0.0.1:11434")`,
            // its typed key MUST remain `local:legacy-unknown:legacy-local:7b`!
            assert_eq!(
                arena_model_result_key(reused_mr, Some("http://127.0.0.1:11434")),
                "local:legacy-unknown:legacy-local:7b"
            );

            // 4) C11-L03 + C12-L03: Per-run Arc<AtomicBool> cancel tokens isolate Run 1 from Run 2
            //    even under delayed Cancel A arriving AFTER Run 2's Cancel B!
            {
                let tok1 = Arc::new(AtomicBool::new(false));
                let tok2 = Arc::new(AtomicBool::new(false));
                // Cancel A captures Run 1's token before Run 1 ends
                let delayed_cancel_a = tok1.clone();
                // Run 2 starts & installs tok2; Cancel B cancels Run 2
                {
                    let mut slot = active_cancel_slot().lock().unwrap();
                    *slot = Some(tok2.clone());
                }
                assert!(request_cancel());
                assert!(tok2.load(Ordering::SeqCst));
                // Delayed Cancel A now mutates tok1 ONLY — tok2 MUST stay true!
                delayed_cancel_a.store(true, Ordering::SeqCst);
                assert!(tok1.load(Ordering::SeqCst));
                assert!(
                    tok2.load(Ordering::SeqCst),
                    "C12-L03: Delayed Cancel A for Run 1 MUST NEVER overwrite or clear Run 2's cancel token!"
                );
                // And conversely, cancelling tok1 does NOT affect a fresh uncancelled Run 3!
                let tok3 = Arc::new(AtomicBool::new(false));
                assert!(!tok3.load(Ordering::SeqCst));
                if let Ok(mut slot) = active_cancel_slot().lock() {
                    *slot = None;
                }
            }

            // 5) Cycle 13 C12-M08 + C12-M09 + C12-M10 + C12-M14:
            //    - Typed key comparator preserves case-sensitive URL path (`/Team/v1` != `/team/v1`)
            //    - Blind votes reject nonexistent task IDs
            //    - Concurrent blind vote is preserved when judge_verdict merges via `update_arena_run_payload_txn`
            //    - Judge prompt uses opaque `target_1`/`target_2` aliases with ZERO local gateway URL leak!
            {
                assert!(arena_typed_keys_equal(
                    "local:http://127.0.0.1:18080/Team/v1:qwen3.5:9b",
                    "local:HTTP://127.0.0.1:18080/Team/v1:QWEN3.5:9B"
                ));
                assert!(
                    !arena_typed_keys_equal(
                        "local:http://127.0.0.1:18080/Team/v1:qwen3.5:9b",
                        "local:http://127.0.0.1:18080/team/v1:qwen3.5:9b"
                    ),
                    "C12-M08: Typed Arena keys MUST keep URL path case-sensitive (`/Team/v1` != `/team/v1`)!"
                );

                // Nonexistent task ID MUST be rejected by `record_blind_vote`!
                let bad_task = record_blind_vote(&db, "arn_c12_m08", "nonexistent-task", &local_key);
                assert!(
                    bad_task.is_err(),
                    "C12-M09: Blind vote for nonexistent task ID MUST be rejected!"
                );

                // Case-sensitive gateway run for C12-M08 + C12-M14 + C12-M10
                let mut priv_mr = mk_mr("local", Some("http://127.0.0.1:18080/ConfidentialProject".into()), false);
                priv_mr.model = "qwen3.5:9b".into();
                let mut lower_mr = mk_mr("local", Some("http://127.0.0.1:18080/confidentialproject".into()), false);
                lower_mr.model = "qwen3.5:9b".into();
                let priv_key = arena_model_result_key(&priv_mr, None);
                let lower_key = arena_model_result_key(&lower_mr, None);
                assert_ne!(priv_key, lower_key);

                let priv_run = ArenaRunResult {
                    id: "arn_c13_priv".into(),
                    suite: "codigo_tools".into(),
                    suite_label_pt: "Código".into(),
                    suite_label_en: "Code".into(),
                    models_tested: vec!["qwen3.5:9b".into(), "qwen3.5:9b".into()],
                    tasks_count: 1,
                    winner_model: Some("qwen3.5:9b".into()),
                    summary_pt: "ok".into(),
                    summary_en: "ok".into(),
                    duration_secs: 1.0,
                    cancelled: false,
                    results: vec![priv_mr, lower_mr],
                    blind_votes: HashMap::new(),
                    judge_verdict: None,
                    tasks_fingerprint: "fp_priv".into(),
                    ollama_base: None,
                    system_context: None,
                    fresh_models_count: 2,
                    reused_models_count: 0,
                    rubric_version: "v2".into(),
                    mutation_revision: 0,
                    created_at: now.clone(),
                };
                db.insert_arena_run(
                    &priv_run.id,
                    &priv_run.suite,
                    priv_run.winner_model.as_deref(),
                    &priv_run.summary_pt,
                    &serde_json::to_string(&priv_run).unwrap(),
                    &now,
                )
                .unwrap();

                // C12-M14: Opaque judge prompt MUST NOT leak `/ConfidentialProject` or `18080`!
                let (j_prompt, alias_map) = build_judge_prompt_and_aliases(&priv_run);
                assert!(
                    !j_prompt.contains("ConfidentialProject") && !j_prompt.contains("18080"),
                    "C12-M14: Judge prompt MUST NOT disclose internal local gateway URLs or paths!"
                );
                assert!(j_prompt.contains("target_1") && j_prompt.contains("target_2"));
                let aliased_json = json!({
                    "model_scores": { "target_1": 94.0, "target_2": 71.0 },
                    "model_notes": { "target_1": "upper path", "target_2": "lower path" }
                });
                let (a_scores, a_notes) = parse_judge_maps_typed(&priv_run, &aliased_json, Some(&alias_map));
                assert_eq!(a_scores.get(&priv_key).copied(), Some(94.0));
                assert_eq!(a_scores.get(&lower_key).copied(), Some(71.0));
                assert_eq!(a_notes.get(&priv_key).map(String::as_str), Some("upper path"));

                // C12-M08: Wrong-case typed vote targeting `/CONFIDENTIALPROJECT` is rejected!
                let wrong_case = record_blind_vote(
                    &db,
                    "arn_c13_priv",
                    "t1",
                    "local:http://127.0.0.1:18080/CONFIDENTIALPROJECT/v1:qwen3.5:9b",
                );
                assert!(
                    wrong_case.is_err(),
                    "C12-M08: Wrong-case local gateway path MUST NOT resolve to `/ConfidentialProject`!"
                );

                // C12-M10: Simulate judge reading snapshot (0 votes), concurrent user recording blind
                // vote on `t1`, then judge merging ONLY `judge_verdict` via transactional update ->
                // blind vote MUST survive!
                let _voted_priv = record_blind_vote(&db, "arn_c13_priv", "t1", &priv_key).unwrap();
                let verdict = ArenaJudgeVerdict {
                    judge_provider: "codex".into(),
                    judged_at: now.clone(),
                    summary_pt: "ok".into(),
                    model_scores: a_scores,
                    model_notes: a_notes,
                };
                let merged: ArenaRunResult = db
                    .update_arena_run_payload_txn("arn_c13_priv", |latest_raw| {
                        let mut lr: ArenaRunResult = serde_json::from_str(latest_raw)?;
                        lr.judge_verdict = Some(verdict.clone());
                        Ok((serde_json::to_string(&lr)?, lr))
                    })
                    .unwrap();
                assert_eq!(
                    merged.blind_votes.get("t1").map(String::as_str),
                    Some(priv_key.as_str()),
                    "C12-M10: Judge transactional merge MUST preserve concurrent blind votes!"
                );
                assert!(merged.judge_verdict.is_some());
            }

            // 6) Cycle 14 C13-M03 + C13-M06 + C13-M11 + C13-L01:
            //    - Embedded `/v1:` in gateway path stays strictly case-sensitive!
            //    - `record_blind_vote` increments monotonic `mutation_revision`!
            //    - All-error outcomes are disqualified from winner eligibility!
            {
                let mut emb_upper = mk_mr("local", Some("http://127.0.0.1:18080/Team/v1:Team".into()), false);
                emb_upper.model = "m:7b".into();
                let mut emb_lower = mk_mr("local", Some("http://127.0.0.1:18080/Team/v1:team".into()), false);
                emb_lower.model = "m:7b".into();
                let k_up = arena_model_result_key(&emb_upper, None);
                let k_lo = arena_model_result_key(&emb_lower, None);
                assert_ne!(k_up, k_lo);
                assert!(arena_typed_key_matches_result(&k_up, &emb_upper, None));
                assert!(
                    !arena_typed_key_matches_result(&k_lo, &emb_upper, None),
                    "C13-M06: Embedded `/v1:` gateway path MUST stay strictly case-sensitive!"
                );
                assert!(arena_typed_keys_equal(&k_up, &k_up));
                assert!(!arena_typed_keys_equal(&k_up, &k_lo));

                let mut emb_run = ArenaRunResult {
                    id: "arn_c14_emb".into(),
                    suite: "codigo_tools".into(),
                    suite_label_pt: "Código".into(),
                    suite_label_en: "Code".into(),
                    models_tested: vec!["m:7b".into(), "m:7b".into()],
                    tasks_count: 1,
                    winner_model: Some("m:7b".into()),
                    summary_pt: "ok".into(),
                    summary_en: "ok".into(),
                    duration_secs: 1.0,
                    cancelled: false,
                    results: vec![emb_upper, emb_lower],
                    blind_votes: HashMap::new(),
                    judge_verdict: None,
                    tasks_fingerprint: "fp_emb".into(),
                    ollama_base: None,
                    system_context: None,
                    fresh_models_count: 2,
                    reused_models_count: 0,
                    rubric_version: "v2".into(),
                    mutation_revision: 0,
                    created_at: now.clone(),
                };
                db.insert_arena_run(
                    &emb_run.id,
                    &emb_run.suite,
                    emb_run.winner_model.as_deref(),
                    &emb_run.summary_pt,
                    &serde_json::to_string(&emb_run).unwrap(),
                    &now,
                )
                .unwrap();
                let v1 = record_blind_vote(&db, "arn_c14_emb", "t1", &k_up).unwrap();
                assert_eq!(v1.mutation_revision, 1, "C13-M03: First vote MUST bump mutation_revision to 1!");
                let v2 = record_blind_vote(&db, "arn_c14_emb", "t1", &k_lo).unwrap();
                assert_eq!(v2.mutation_revision, 2, "C13-M03: Second vote MUST bump mutation_revision to 2!");
                assert_eq!(v2.blind_votes.get("t1").map(String::as_str), Some(k_lo.as_str()));

                let (j_emb, _) = parse_judge_maps_typed(&v2, &json!({ "model_scores": { k_up.clone(): 88.0 } }), None);
                assert_eq!(j_emb.get(&k_up).copied(), Some(88.0));
                assert!(j_emb.get(&k_lo).is_none());

                // C13-M11: All-error target disqualified from winner eligibility!
                emb_run.results[0].tasks[0].error = Some("warmup persistence error".into());
                emb_run.results[0].tasks[0].verified_by = "error".into();
                assert!(is_arena_result_all_errors(&emb_run.results[0]));
                assert!(!is_arena_result_all_errors(&emb_run.results[1]));
                let summary_en_all_err = build_run_summary_en(&emb_run.results[..1], 1, 0, false);
                assert!(summary_en_all_err.contains("No winner"));

                // C14-H02: Unicode key splitting byte boundary 6 MUST NOT panic or poison DB mutex!
                assert!(
                    !arena_typed_key_matches_result("abcdeé", &emb_run.results[0], None),
                    "C14-H02: Non-ASCII UTF-8 string whose byte 6 splits a char MUST return false without panicking!"
                );
                assert!(
                    record_blind_vote(&db, "arn_c14_emb", "t1", "abcdeé").is_err(),
                    "C14-H02: Malformed Unicode vote MUST fail cleanly!"
                );
                // DB mutex MUST remain usable after malformed Unicode vote!
                assert!(db.list_arena_runs(5).is_ok());

                // C14-M07: Cancelled partial run produces cancelled summary (no winner)!
                let summary_en_cancel = build_run_summary_en(&emb_run.results, 2, 0, true);
                assert!(summary_en_cancel.contains("cancelled") && summary_en_cancel.contains("no winner"));

                // C14-M08: Duplicate resolved targets (`rnj-1` and `rnj-1:latest`) deduplicate to one target!
                let dedup_req = StartArenaRunReq {
                    suite: None,
                    models: vec![],
                    targets: vec![
                        ArenaTargetSpec { kind: "local".into(), model: "rnj-1".into(), endpoint: None },
                        ArenaTargetSpec { kind: "local".into(), model: "rnj-1:latest".into(), endpoint: None },
                    ],
                    task_ids: vec![],
                    skip_tested: false,
                    allow_external_personal_tasks: false,
                    ollama_endpoint: None,
                };
                let dedup_res = resolve_arena_targets(
                    &dedup_req,
                    &["rnj-1:latest".into()],
                    "http://127.0.0.1:11434",
                )
                .unwrap();
                assert_eq!(dedup_res.len(), 1, "C14-M08: Duplicate canonical targets MUST be deduplicated!");

                // C15-H01: Explicit `omit_repo` OR cloud empty `repo_path` MUST NOT fall back to `repos[0]`!
                let fake_repos = vec![DetectedRepo {
                    name: "SecretRepoA".into(),
                    path: "D:/Dev/SecretRepoA".into(),
                }];
                assert_eq!(resolve_codesign_repo("codex", None, false, &fake_repos), None);
                assert_eq!(resolve_codesign_repo("codex", Some(""), true, &fake_repos), None);
                assert_eq!(resolve_codesign_repo("local", Some(""), true, &fake_repos), None);
                assert_eq!(
                    resolve_codesign_repo("local", None, false, &fake_repos).as_deref(),
                    Some("D:/Dev/SecretRepoA")
                );
                // C15-H02: Scoped past failures exclude other repos & empty selection, and redact secrets!
                assert!(collect_scoped_past_failures(&db, None).is_empty());

                // C15-L02: Whitespace-padded `" error "` is treated identically as an error!
                let mut err_pad = emb_run.results[0].clone();
                err_pad.tasks[0].error = None;
                err_pad.tasks[0].verified_by = " error ".into();
                assert!(is_arena_result_all_errors(&err_pad));

                // C15-L03: Historical cancelled run clears winner & overrides stale winner summary!
                let mut hist_cancel = emb_run.clone();
                hist_cancel.id = "arn_c16_hist_cancel".into();
                hist_cancel.cancelled = true;
                hist_cancel.winner_model = Some("stale-win".into());
                hist_cancel.summary_pt = "Stale winner summary".into();
                hist_cancel.summary_en = "Stale winner summary".into();
                db.insert_arena_run(
                    &hist_cancel.id,
                    &hist_cancel.suite,
                    hist_cancel.winner_model.as_deref(),
                    &hist_cancel.summary_pt,
                    &serde_json::to_string(&hist_cancel).unwrap(),
                    &now,
                )
                .unwrap();
                let ov_c16 = get_arena_overview(&db, &EquinoxConfig::default()).await;
                let loaded_cancel = ov_c16.runs.iter().find(|r| r.id == "arn_c16_hist_cancel").unwrap();
                assert!(loaded_cancel.winner_model.is_none());
                assert!(loaded_cancel.summary_pt.contains("cancelada"));
                assert!(loaded_cancel.summary_en.contains("cancelled"));

                // C16-H02: Inline unquoted credentials after ordinary prose MUST be redacted!
                let inline_redacted = redact_secrets("Database connection failed password=examplePrivateValue42");
                assert!(
                    !inline_redacted.contains("examplePrivateValue42"),
                    "C16-H02: Inline unquoted password MUST be redacted! got: {inline_redacted}"
                );
                assert!(
                    !crate::review::has_unresolved_secret_marker(&crate::review::redact_secrets_in_diff(
                        "Database connection failed password=examplePrivateValue42"
                    )),
                    "C16-H02: Redacted inline credential MUST pass unresolved-secret check!"
                );

                // C16-L01 + C17-L01: Cancelled run clears winner, summary AND winner-bearing judge verdict!
                let mut cancel_with_judge = hist_cancel.clone();
                cancel_with_judge.judge_verdict = Some(ArenaJudgeVerdict {
                    judge_provider: "local".into(),
                    judged_at: now.clone(),
                    summary_pt: "Winner M".into(),
                    model_scores: HashMap::new(),
                    model_notes: HashMap::new(),
                });
                normalize_arena_run_for_read(&mut cancel_with_judge);
                assert!(cancel_with_judge.judge_verdict.is_none());
                assert!(cancel_with_judge.winner_model.is_none());

                // C17-H01: Punctuated `#` password, `ACCESS_KEY`, and partial placeholder fail closed!
                assert!(
                    !crate::review::has_unresolved_secret_marker(&crate::review::redact_secrets_in_diff(
                        "Database connection failed password=p#ExampleOnly42"
                    ))
                );
                assert!(
                    !crate::review::has_unresolved_secret_marker(&crate::review::redact_secrets_in_diff(
                        "Database connection failed ACCESS_KEY=ExampleOnly42"
                    ))
                );
                assert!(
                    crate::review::has_unresolved_secret_marker("password=[REDACTED_SECRET]leak"),
                    "C17-H01: Partial redaction placeholder MUST fail unresolved-secret check!"
                );

                // C17-M01: Judge prompt builder sanitizes embedded secrets before cloud dispatch!
                let mut sec_run = emb_run.clone();
                sec_run.results[0].tasks[0].output_preview = "oops password=p#ExampleOnly42".into();
                let (j_prompt, _) = build_judge_prompt_and_aliases(&sec_run);
                assert!(!j_prompt.contains("ExampleOnly42"));
                assert!(!crate::review::has_unresolved_secret_marker(&j_prompt));

                // C17-M04: Blind vote on a run with only duplicate canonical competitors MUST be rejected!
                let mut dup_only = emb_run.clone();
                dup_only.id = "arn_c18_dup_only".into();
                dup_only.results[0].endpoint_base = Some("http://localhost:11434".into());
                dup_only.results[0].model = "Model-A:7B".into();
                dup_only.results[1].endpoint_base = Some("HTTP://LOCALHOST:11434".into());
                dup_only.results[1].model = "model-a:7b".into();
                db.insert_arena_run(
                    &dup_only.id,
                    &dup_only.suite,
                    None,
                    "ok",
                    &serde_json::to_string(&dup_only).unwrap(),
                    &now,
                )
                .unwrap();
                assert!(
                    record_blind_vote(&db, "arn_c18_dup_only", "t1", "tie").is_err(),
                    "C17-M04: Self-comparison duplicate-only run MUST reject blind vote!"
                );
                assert!(
                    record_blind_vote(&db, "arn_c16_hist_cancel", "t1", "tie").is_ok()
                );

                // C18-H02: `resolve_codesign_repo` preserves native trailing spaces on POSIX paths!
                assert_eq!(
                    resolve_codesign_repo("codex", Some("/repos/project "), false, &[]),
                    Some("/repos/project ".to_string()),
                    "C18-H02: Native trailing spaces MUST be preserved through repo selection!"
                );

                // C18-H03: Cloud policy gates repo_dna/replay personal tasks & unisolated Gemini!
                let mk_task = |id: &str, suite: &str, by: &str| ArenaTaskRow {
                    id: id.into(),
                    suite: suite.into(),
                    title: id.into(),
                    category: "coding".into(),
                    prompt: "hello".into(),
                    must_contain: vec![],
                    must_not_contain: vec![],
                    require_json: false,
                    max_words: None,
                    weight: 1,
                    is_builtin: false,
                    enabled: true,
                    curated_by: by.into(),
                    local_only: by == "repo_dna" || by == "replay" || by == "local" || suite == "personal",
                    created_at: now.clone(),
                    updated_at: now.clone(),
                };
                let codex_t = ArenaResolvedTarget::Cloud {
                    model: "codex/gpt-5".into(),
                    provider: "codex".into(),
                };
                let gemini_t = ArenaResolvedTarget::Cloud {
                    model: "gemini/default".into(),
                    provider: "gemini".into(),
                };
                assert!(validate_arena_cloud_policy(&[mk_task("p1", "personal", "repo_dna")], &[codex_t.clone()], false).is_err());
                assert!(validate_arena_cloud_policy(&[mk_task("p2", "personal", "replay")], &[codex_t.clone()], false).is_err());
                assert!(validate_arena_cloud_policy(&[mk_task("p_loc", "custom", "local")], &[codex_t.clone()], false).is_err());
                assert!(validate_arena_cloud_policy(&[mk_task("p1", "personal", "repo_dna")], &[codex_t.clone()], true).is_ok());
                assert!(validate_arena_cloud_policy(&[mk_task("p3", "personal", "user")], &[gemini_t.clone()], true).is_err());
                assert!(validate_arena_cloud_policy(&[mk_task("p_loc", "custom", "local")], &[gemini_t], true).is_err());

                // C19-H02: Sticky `local_only` cannot be downgraded by subsequent upsert/edit!
                let mut sticky = mk_task("c19_sticky", "personal", "local");
                sticky.local_only = true;
                db.upsert_arena_task(&sticky).unwrap();
                let mut downgrade = sticky.clone();
                downgrade.suite = "custom".into();
                downgrade.curated_by = "user".into();
                downgrade.local_only = false;
                db.upsert_arena_task(&downgrade).unwrap();
                let reloaded = db
                    .list_arena_tasks()
                    .unwrap()
                    .into_iter()
                    .find(|t| t.id == "c19_sticky")
                    .unwrap();
                assert!(reloaded.local_only, "C19-H02: local_only MUST remain sticky across edits!");
                assert!(validate_arena_cloud_policy(&[reloaded], &[codex_t], false).is_err());

                // C19-M04: Padded stored task_id (`" x "`) matches peer `"x"` in record_blind_vote!
                let mut pad_run = emb_run.clone();
                pad_run.id = "arn_c19_padded_tid".into();
                pad_run.results[0].tasks[0].task_id = " x ".into();
                pad_run.results[1].tasks[0].task_id = "x".into();
                db.insert_arena_run(
                    &pad_run.id,
                    &pad_run.suite,
                    None,
                    "ok",
                    &serde_json::to_string(&pad_run).unwrap(),
                    &now,
                )
                .unwrap();
                assert!(
                    record_blind_vote(&db, "arn_c19_padded_tid", "x", "tie").is_ok(),
                    "C19-M04: Trimmed vote MUST match padded stored task_id!"
                );

                let san = prepare_arena_cloud_prompt("oops password=p,ExampleOnly42").unwrap();
                assert!(!san.contains("ExampleOnly42"));

                // C20-H01: Legacy Cycle-19 DB schema migration backfill + sticky upsert + replace_personal!
                let mig_path = dir.join("legacy_c19.db");
                {
                    let raw_conn = rusqlite::Connection::open(&mig_path).unwrap();
                    raw_conn.execute_batch(
                        "CREATE TABLE arena_tasks (
                            id TEXT PRIMARY KEY,
                            suite TEXT NOT NULL,
                            title TEXT NOT NULL,
                            category TEXT NOT NULL,
                            prompt TEXT NOT NULL,
                            must_contain_json TEXT NOT NULL DEFAULT '[]',
                            must_not_contain_json TEXT NOT NULL DEFAULT '[]',
                            require_json INTEGER NOT NULL DEFAULT 0,
                            max_words INTEGER,
                            weight INTEGER NOT NULL DEFAULT 2,
                            enabled INTEGER NOT NULL DEFAULT 1,
                            is_builtin INTEGER NOT NULL DEFAULT 0,
                            curated_by TEXT NOT NULL DEFAULT 'builtin',
                            created_at TEXT NOT NULL,
                            updated_at TEXT NOT NULL
                        );
                        INSERT INTO arena_tasks VALUES (
                            'leg_dna_1', 'personal', 'Legacy DNA', 'coding', 'secret snippet',
                            '[]', '[]', 0, NULL, 2, 1, 0, 'repo_dna', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
                        );",
                    ).unwrap();
                }
                let mig_db = Db::open(&mig_path).unwrap();
                let leg_row = mig_db
                    .list_arena_tasks()
                    .unwrap()
                    .into_iter()
                    .find(|t| t.id == "leg_dna_1")
                    .unwrap();
                assert!(leg_row.local_only, "C20-H01: Migrated legacy personal/repo_dna task MUST backfill local_only=true!");
                let mut try_down = leg_row.clone();
                try_down.suite = "custom".into();
                try_down.curated_by = "user".into();
                try_down.local_only = false;
                let persisted = mig_db.upsert_arena_task_returning(&try_down).unwrap();
                assert!(persisted.local_only, "C20-H01 + C20-L01: Returned row MUST reflect sticky local_only=true!");
                let replaced = mig_db.replace_personal_arena_tasks(&[try_down.clone()]).unwrap();
                assert!(replaced[0].local_only, "C20-H01: replace_personal MUST preserve sticky local_only on reused ID!");
                drop(mig_db);

                // C20-M03: Canonicalize padded ID & reject collision + conflicting historical duel vote!
                let padded_ins = mk_task(" canon_t ", "custom", "user");
                let persisted_canon = db.upsert_arena_task_returning(&padded_ins).unwrap();
                assert_eq!(persisted_canon.id, "canon_t");
                {
                    let raw_conn = rusqlite::Connection::open(dir.join("arena_c12.db")).unwrap();
                    raw_conn.execute(
                        "INSERT INTO arena_tasks (id, suite, title, category, prompt, must_contain_json, must_not_contain_json, require_json, max_words, weight, enabled, is_builtin, curated_by, local_only, created_at, updated_at)
                         VALUES (' raw_col ', 'custom', 'Raw', 'coding', 'p', '[]', '[]', 0, NULL, 1, 1, 0, 'user', 0, ?1, ?1)",
                        rusqlite::params![now],
                    ).unwrap();
                }
                let col_attempt = mk_task("raw_col", "custom", "user");
                assert!(
                    db.upsert_arena_task_returning(&col_attempt).is_err(),
                    "C20-M03: Colliding padded task ID MUST be rejected!"
                );

                let mut clash_run = emb_run.clone();
                clash_run.id = "arn_c20_clash".into();
                let mut t_parse = clash_run.results[0].tasks[0].clone();
                t_parse.task_id = " t1 ".into();
                t_parse.task_title = "Parse".into();
                clash_run.results[0].tasks[0].task_title = "Sort".into();
                clash_run.results[0].tasks.push(t_parse);
                db.insert_arena_run(
                    &clash_run.id,
                    &clash_run.suite,
                    None,
                    "ok",
                    &serde_json::to_string(&clash_run).unwrap(),
                    &now,
                )
                .unwrap();
                assert!(
                    record_blind_vote(&db, "arn_c20_clash", "t1", "tie").is_err(),
                    "C20-M03: Conflicting historical task IDs MUST block blind vote!"
                );

                // C21-M01: Same canonical `task_id` with conflicting titles MUST also block blind vote!
                let mut same_id_clash = emb_run.clone();
                same_id_clash.id = "arn_c21_same_id_clash".into();
                same_id_clash.results[0].tasks[0].task_id = "t1".into();
                same_id_clash.results[0].tasks[0].task_title = "Sort".into();
                let mut t_same = same_id_clash.results[0].tasks[0].clone();
                t_same.task_title = "Parse".into();
                same_id_clash.results[0].tasks.push(t_same);
                assert!(
                    conflicting_trimmed_task_ids(&same_id_clash).contains("t1"),
                    "C21-M01: Conflicting titles under same canonical task_id MUST be flagged!"
                );

                // C21-L02: Separate `personal` row keeps sticky `local_only` through delete & recreate.
                let mut p_orig = mk_task("c21_personal_keep", "personal", "user");
                p_orig.local_only = true;
                let saved_p = db.replace_personal_arena_tasks(&[p_orig]).unwrap();
                assert_eq!(saved_p.len(), 1);
                assert!(saved_p[0].local_only);
                let mut p_recreated = mk_task("c21_personal_keep", "personal", "user");
                p_recreated.local_only = false;
                let saved_p2 = db.replace_personal_arena_tasks(&[p_recreated]).unwrap();
                assert_eq!(saved_p2.len(), 1);
                assert!(
                    saved_p2[0].local_only,
                    "C21-L02: Recreated personal task MUST retain sticky local_only=true across replace!"
                );

                // C21-M02: Append-mode batch MUST reject duplicate canonical IDs atomically (zero partial commits).
                let dup_a = mk_task("c21_batch_dup", "custom", "user");
                let dup_b = mk_task(" c21_batch_dup ", "custom", "user");
                let first_ok = mk_task("c21_batch_first_rolled_back", "custom", "user");
                assert!(
                    db.upsert_arena_tasks_batch_returning(&[first_ok, dup_a, dup_b]).is_err(),
                    "C21-M02: Duplicate canonical IDs in append batch MUST fail!"
                );
                assert!(
                    db.list_arena_tasks().unwrap().iter().all(|t| t.id != "c21_batch_first_rolled_back"),
                    "C21-M02: Failed append batch MUST roll back atomically!"
                );
            }

            drop(db);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
