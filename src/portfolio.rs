use crate::config::{EquinoxConfig, ReportedQuotaSnapshot};
use crate::db::{AgentMessage, Db};
use chrono::{DateTime, Datelike, Duration as ChronoDuration, Local, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use tokio::sync::broadcast;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanTierSpec {
    pub id: String,
    pub provider: String,
    pub name: String,
    pub monthly_usd: f64,
    /// Realistic monthly API-equivalent value capacity before hitting weekly/burst ceilings
    pub monthly_api_capacity_usd: f64,
    /// Weekly API-equivalent value capacity (monthly / 4.0)
    pub weekly_api_capacity_usd: f64,
    pub note_pt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodexLiveTelemetry {
    pub used_percent: f32,
    pub window_minutes: i64,
    pub resets_at_epoch: i64,
    pub resets_at_iso: String,
    pub plan_type: Option<String>,
    pub observed_at_iso: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReportQuotaReq {
    pub provider: String,
    /// 0.0..=100.0 real weekly quota utilization percentage (optional if `remaining_pct` is supplied)
    #[serde(default)]
    pub weekly_used_pct: Option<f32>,
    /// Optional 0.0..=100.0 remaining weekly quota percentage (converted as `100 - remaining_pct`)
    #[serde(default)]
    pub remaining_pct: Option<f32>,
    /// Optional exact ISO-8601 or Unix epoch reset timestamp
    #[serde(default)]
    pub reset_at: Option<String>,
    /// Optional hours until weekly reset (e.g. `132.0` for "5d 12h")
    #[serde(default)]
    pub reset_in_hours: Option<f64>,
    /// Optional weekday 0=Mon..6=Sun if exact timestamp isn't known
    #[serde(default)]
    pub reset_weekday: Option<u8>,
    /// Optional tier id (e.g. "claude_max_20x", "codex_pro", "gemini_ultra") or plan name
    #[serde(default)]
    pub plan_tier: Option<String>,
    #[serde(default)]
    pub monthly_usd: Option<f64>,
    /// "mcp_report" | "user_calibrated" | "codex_telemetry"
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderDemandBrief {
    pub provider: String,
    pub label: String,
    pub api_usd_30d: f64,
    pub share_pct: u8,
    pub current_tier_id: String,
    pub current_monthly_usd: f64,
    pub tasks_30d: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanComboEvaluation {
    pub id: String,
    pub label_pt: String,
    pub claude_tier: String,
    pub claude_name: String,
    pub claude_usd: f64,
    pub codex_tier: String,
    pub codex_name: String,
    pub codex_usd: f64,
    pub gemini_tier: String,
    pub gemini_name: String,
    pub gemini_usd: f64,
    pub monthly_cost_usd: f64,
    pub coverage_pct: u8,
    pub savings_vs_current_monthly_usd: f64,
    pub savings_vs_current_annual_usd: f64,
    pub effective_roi_multiplier: f64,
    pub distinct_paid_providers: usize,
    pub efficiency_score: f64,
    pub rationale_pt: String,
    pub badge_pt: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanPortfolioOptimizer {
    pub generated_at: String,
    pub measured_30d_api_usd: f64,
    pub local_gpu_offload_potential_pct: u8,
    pub spillover_flex_pct: u8,
    pub current_monthly_usd: f64,
    pub current_coverage_pct: u8,
    pub tiers_catalog: Vec<PlanTierSpec>,
    pub provider_demands: Vec<ProviderDemandBrief>,
    pub current_eval: PlanComboEvaluation,
    pub best_value: PlanComboEvaluation,
    pub leanest_viable: PlanComboEvaluation,
    pub max_per_dollar: PlanComboEvaluation,
    /// Optimal combination at every distinct monthly budget point for interactive slider
    pub pareto_frontier: Vec<PlanComboEvaluation>,
    pub summary_pt: String,
}

pub fn all_plan_tiers() -> Vec<PlanTierSpec> {
    vec![
        // Claude
        PlanTierSpec {
            id: "claude_free".into(),
            provider: "claude".into(),
            name: "Grátis".into(),
            monthly_usd: 0.0,
            monthly_api_capacity_usd: 25.0,
            weekly_api_capacity_usd: 6.5,
            note_pt: "Uso ocasional / chats curtos".into(),
        },
        PlanTierSpec {
            id: "claude_pro".into(),
            provider: "claude".into(),
            name: "Pro ($20)".into(),
            monthly_usd: 20.0,
            monthly_api_capacity_usd: 340.0,
            weekly_api_capacity_usd: 85.0,
            note_pt: "Entrada — bom p/ arquitetura pontual e revisões".into(),
        },
        PlanTierSpec {
            id: "claude_max_5x".into(),
            provider: "claude".into(),
            name: "Max 5× ($100)".into(),
            monthly_usd: 100.0,
            monthly_api_capacity_usd: 2200.0,
            weekly_api_capacity_usd: 550.0,
            note_pt: "5× Pro — excelente equilíbrio em sessões diárias".into(),
        },
        PlanTierSpec {
            id: "claude_max_20x".into(),
            provider: "claude".into(),
            name: "Max 20× ($200)".into(),
            monthly_usd: 200.0,
            monthly_api_capacity_usd: 12800.0,
            weekly_api_capacity_usd: 3200.0,
            note_pt: "Heavy user — múltiplas sessões Opus/Sonnet paralelas".into(),
        },
        // Codex / ChatGPT
        PlanTierSpec {
            id: "codex_free".into(),
            provider: "codex".into(),
            name: "Grátis".into(),
            monthly_usd: 0.0,
            monthly_api_capacity_usd: 20.0,
            weekly_api_capacity_usd: 5.0,
            note_pt: "Sem Codex CLI intensivo".into(),
        },
        PlanTierSpec {
            id: "codex_plus".into(),
            provider: "codex".into(),
            name: "Plus ($20)".into(),
            monthly_usd: 20.0,
            monthly_api_capacity_usd: 480.0,
            weekly_api_capacity_usd: 120.0,
            note_pt: "Ótimo custo-benefício p/ edições cirúrgicas & testes".into(),
        },
        PlanTierSpec {
            id: "codex_pro".into(),
            provider: "codex".into(),
            name: "Pro ($200)".into(),
            monthly_usd: 200.0,
            monthly_api_capacity_usd: 6800.0,
            weekly_api_capacity_usd: 1700.0,
            note_pt: "Teto semanal gigante (como seus 12% reais hoje)".into(),
        },
        // Google AI / Antigravity
        PlanTierSpec {
            id: "gemini_free".into(),
            provider: "gemini".into(),
            name: "Grátis".into(),
            monthly_usd: 0.0,
            monthly_api_capacity_usd: 75.0,
            weekly_api_capacity_usd: 18.0,
            note_pt: "Cota gratuita limitada".into(),
        },
        PlanTierSpec {
            id: "gemini_pro".into(),
            provider: "gemini".into(),
            name: "AI Pro ($20)".into(),
            monthly_usd: 20.0,
            monthly_api_capacity_usd: 680.0,
            weekly_api_capacity_usd: 170.0,
            note_pt: "Contexto enorme e ótimo valor p/ planejamento".into(),
        },
        PlanTierSpec {
            id: "gemini_ultra".into(),
            provider: "gemini".into(),
            name: "AI Ultra ($200)".into(),
            monthly_usd: 200.0,
            monthly_api_capacity_usd: 18000.0,
            weekly_api_capacity_usd: 4500.0,
            note_pt: "Cota pesada p/ Antigravity + subagentes diários".into(),
        },
        PlanTierSpec {
            id: "gemini_ultra_250".into(),
            provider: "gemini".into(),
            name: "AI Ultra ($250)".into(),
            monthly_usd: 250.0,
            monthly_api_capacity_usd: 20800.0,
            weekly_api_capacity_usd: 5200.0,
            note_pt: "Preço cheio Ultra sem desconto promocional".into(),
        },
    ]
}

pub fn tier_by_id_or_price(provider: &str, tier_id: &str, monthly_usd: f64) -> PlanTierSpec {
    let tiers = all_plan_tiers();
    if let Some(t) = tiers.iter().find(|t| t.id == tier_id) {
        return t.clone();
    }
    // Nearest tier by price for this provider
    tiers
        .into_iter()
        .filter(|t| t.provider == provider)
        .min_by(|a, b| {
            (a.monthly_usd - monthly_usd)
                .abs()
                .partial_cmp(&(b.monthly_usd - monthly_usd).abs())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .unwrap_or_else(|| PlanTierSpec {
            id: format!("{provider}_custom"),
            provider: provider.into(),
            name: format!("Custom (${monthly_usd:.0})"),
            monthly_usd,
            monthly_api_capacity_usd: (monthly_usd * 16.0).max(30.0),
            weekly_api_capacity_usd: (monthly_usd * 4.0).max(8.0),
            note_pt: "Plano personalizado".into(),
        })
}

/// Fast (<2ms) live native reader for Codex CLI's official `rate_limits` telemetry embedded
/// inside `~/.codex/sessions/**/*.jsonl`. Returns the exact weekly `used_percent`, `resets_at`
/// Unix timestamp, and `plan_type` ("pro" / "plus" / "free").
pub fn read_codex_live_rate_limits() -> Option<CodexLiveTelemetry> {
    if cfg!(test) {
        return None;
    }
    let home = dirs::home_dir()?;
    let sessions_dir = home.join(".codex").join("sessions");
    if !sessions_dir.is_dir() {
        return None;
    }

    let mut files: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in walkdir::WalkDir::new(&sessions_dir)
        .max_depth(5)
        .into_iter()
        .flatten()
    {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            if let Ok(meta) = entry.metadata() {
                if let Ok(mtime) = meta.modified() {
                    files.push((mtime, p.to_path_buf()));
                }
            }
        }
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));

    for (mtime, path) in files.into_iter().take(4) {
        if let Some(parsed) = parse_codex_rate_limits_from_tail(&path, mtime) {
            return Some(parsed);
        }
    }
    None
}

fn parse_codex_rate_limits_from_tail(
    path: &PathBuf,
    mtime: std::time::SystemTime,
) -> Option<CodexLiveTelemetry> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let read_bytes = len.min(128 * 1024);
    let start = len.saturating_sub(read_bytes);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = vec![0u8; read_bytes as usize];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
    let text = String::from_utf8_lossy(&buf);

    for line in text.lines().rev() {
        if !line.contains("\"rate_limits\"") {
            continue;
        }
        if let Some(hit) = extract_codex_rate_limits_from_line(line, mtime) {
            return Some(hit);
        }
    }
    None
}

/// C17-CL-L01: Minimum window length (in minutes) required to treat a Codex live rate-limit entry
/// as a true weekly rolling quota (`>= 4320 min = 3 days`), preventing 5-hour (`300m`) or daily
/// (`1440m` / `2880m`) burst windows from masking the 7-day (`10080m`) weekly rolling quota.
pub const MIN_WEEKLY_WINDOW_MINUTES: i64 = 4320;

pub fn extract_codex_rate_limits_from_line(
    line: &str,
    mtime: std::time::SystemTime,
) -> Option<CodexLiveTelemetry> {
    let v: Value = serde_json::from_str(line).ok()?;
    // Supports payload.rate_limits OR top-level rate_limits
    let rl = v
        .get("payload")
        .and_then(|p| p.get("rate_limits"))
        .or_else(|| v.get("rate_limits"))?;

    let primary = rl.get("primary").filter(|x| x.is_object());
    let secondary = rl.get("secondary").filter(|x| x.is_object());
    // M15-01 + C17-CL-L01: Strictly require a true weekly window (>= MIN_WEEKLY_WINDOW_MINUTES) and
    // prefer the longest qualifying window so shorter burst/daily windows NEVER mask weekly quota!
    let chosen = [primary, secondary]
        .into_iter()
        .flatten()
        .filter(|w| {
            w.get("window_minutes")
                .and_then(|m| m.as_i64())
                .unwrap_or(0)
                >= MIN_WEEKLY_WINDOW_MINUTES
        })
        .max_by_key(|w| w.get("window_minutes").and_then(|m| m.as_i64()).unwrap_or(0))?;

    let used_percent = chosen.get("used_percent")?.as_f64()? as f32;
    let window_minutes = chosen
        .get("window_minutes")
        .and_then(|m| m.as_i64())
        .unwrap_or(10080);
    let resets_at_epoch = chosen.get("resets_at")?.as_i64()?;
    let resets_dt = DateTime::<Utc>::from_timestamp(resets_at_epoch, 0)?;
    // M14-07: Ignore expired live rate-limit snapshots whose reset window already elapsed!
    if !cfg!(test) && resets_dt <= Utc::now() {
        return None;
    }
    let plan_type = rl
        .get("plan_type")
        .and_then(|p| p.as_str())
        .map(|s| s.to_string());
    let observed_at: DateTime<Utc> = v
        .get("timestamp")
        .and_then(|t| t.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|| DateTime::<Utc>::from(mtime));

    Some(CodexLiveTelemetry {
        used_percent: used_percent.clamp(0.0, 100.0),
        window_minutes,
        resets_at_epoch,
        resets_at_iso: resets_dt.to_rfc3339(),
        plan_type,
        observed_at_iso: observed_at.to_rfc3339(),
    })
}

/// H14-05 + C14-L-01: O(1) exact-seconds weekly reset window normalizer shared by reporting and dashboard.
/// Steps any anchor timestamp cleanly into `(now_utc, now_utc + 7 days]` with zero unbounded loops and zero
/// fractional-day rounding drift (so `last_utc` is GUARANTEED `<= now_utc`!).
pub fn normalize_weekly_reset_anchor(
    anchor_utc: DateTime<Utc>,
    now_utc: DateTime<Utc>,
    window_secs: i64,
) -> (DateTime<Utc>, DateTime<Utc>) {
    let win = window_secs.clamp(3600, 7 * 86_400);
    let delta = (anchor_utc - now_utc).num_seconds();
    // Map delta into (0, win] in O(1) via Euclidean remainder
    let mut rem = delta.rem_euclid(win);
    if rem == 0 {
        rem = win;
    }
    let next_utc = now_utc + ChronoDuration::seconds(rem);
    let last_utc = next_utc - ChronoDuration::seconds(win);
    (last_utc, next_utc)
}

/// C15-CL-L03 + M15-06 + H16-03: Structured error enum so HTTP & MCP handlers never rely on string prefixes.
#[derive(Debug, Clone)]
pub enum QuotaReportError {
    Validation(String),
    Conflict(String),
    Persist(String),
}

impl std::fmt::Display for QuotaReportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QuotaReportError::Validation(s)
            | QuotaReportError::Conflict(s)
            | QuotaReportError::Persist(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for QuotaReportError {}

/// M16-01: Single shared freshness predicate across BOTH dashboard (`adaptive.rs`) and sync (`portfolio.rs`).
/// Protects BOTH `user_calibrated` AND `mcp_report` (any authoritative non-telemetry report) when newer!
pub fn reported_is_newer_than_codex_live(
    reported: Option<&ReportedQuotaSnapshot>,
    live: &CodexLiveTelemetry,
) -> bool {
    let Some(rep) = reported else {
        return false;
    };
    if rep.source == "codex_telemetry" {
        return false;
    }
    let Some(rep_dt) = DateTime::parse_from_rfc3339(&rep.reported_at)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
    else {
        return false;
    };
    let Some(obs_dt) = DateTime::parse_from_rfc3339(&live.observed_at_iso)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
    else {
        return false;
    };
    rep_dt > obs_dt
}

/// H17-04 + M17-06: Composite optimistic concurrency token capturing BOTH the monotonic
/// per-provider config revision (incremented on every tier/price/reset/cap/quota mutation) AND
/// `reported_at`, so concurrent non-timestamp mutations or cross-process standalone MCP writes
/// are always detected before saving!
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderQuotaRevision {
    pub rev: u64,
    pub reported_at: Option<String>,
}

pub fn capture_provider_quota_revision(
    cfg: &EquinoxConfig,
    provider: &str,
) -> ProviderQuotaRevision {
    let prov = canonical_quota_provider(provider).unwrap_or(provider);
    ProviderQuotaRevision {
        rev: cfg.weekly_quota.provider_revision(prov),
        reported_at: cfg
            .weekly_quota
            .reported
            .get(prov)
            .map(|p| p.reported_at.clone()),
    }
}

/// Validated, lock-free quota report payload produced before acquiring the config write lock (M15-03).
#[derive(Debug, Clone)]
pub struct ValidatedQuotaReport {
    pub provider: String,
    pub used_pct: f32,
    pub mapped_tier: Option<&'static str>,
    pub raw_plan_tier: Option<String>,
    pub monthly_usd: Option<f64>,
    pub reset_action: QuotaResetAction,
    pub source: String,
    pub note: Option<String>,
    pub now_utc: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub enum QuotaResetAction {
    KeepExisting,
    SetExact { reset_iso: String, weekday: u8 },
    SetWeekdayClearExact(u8),
}

fn canonical_quota_provider(raw: &str) -> Result<&'static str, QuotaReportError> {
    let low = raw.trim().to_ascii_lowercase();
    if low == "claude" || low == "anthropic" {
        Ok("claude")
    } else if low == "codex" || low == "openai" || low == "chatgpt" {
        Ok("codex")
    } else if low == "gemini" || low == "antigravity" || low == "agy" || low == "google" {
        Ok("gemini")
    } else {
        Err(QuotaReportError::Validation(format!(
            "Unsupported provider `{raw}` (expected claude, codex, or gemini)"
        )))
    }
}

/// Pure validation step (zero locks, zero mutation) — H15-03 + M15-03.
pub fn validate_quota_report(req: &ReportQuotaReq) -> Result<ValidatedQuotaReport, QuotaReportError> {
    let prov = canonical_quota_provider(&req.provider)?;

    // M14-05: Require exactly one finite percentage in 0..=100 (reject empty or conflicting requests!)
    let pct = match (req.weekly_used_pct, req.remaining_pct) {
        (Some(u), None) => {
            if !u.is_finite() || !(0.0..=100.0).contains(&u) {
                return Err(QuotaReportError::Validation(
                    "`weekly_used_pct` must be a finite number between 0 and 100".into(),
                ));
            }
            u
        }
        (None, Some(rem)) => {
            if !rem.is_finite() || !(0.0..=100.0).contains(&rem) {
                return Err(QuotaReportError::Validation(
                    "`remaining_pct` must be a finite number between 0 and 100".into(),
                ));
            }
            100.0 - rem
        }
        (Some(_), Some(_)) => {
            return Err(QuotaReportError::Validation(
                "Provide either `weekly_used_pct` or `remaining_pct`, not both".into(),
            ));
        }
        (None, None) => {
            return Err(QuotaReportError::Validation(
                "Missing `weekly_used_pct` or `remaining_pct` (0..100)".into(),
            ));
        }
    };

    let mapped_tier = req.plan_tier.as_deref().and_then(|tid| {
        let norm = tid.trim().to_ascii_lowercase();
        match (prov, norm.as_str()) {
            ("claude", "free" | "claude_free") => Some("claude_free"),
            ("claude", "pro" | "claude_pro") => Some("claude_pro"),
            ("claude", "max" | "max_5x" | "claude_max_5x" | "100") => Some("claude_max_5x"),
            ("claude", "max_20x" | "claude_max_20x" | "200") => Some("claude_max_20x"),
            ("codex", "free" | "codex_free") => Some("codex_free"),
            ("codex", "plus" | "codex_plus" | "20") => Some("codex_plus"),
            ("codex", "pro" | "codex_pro" | "200") => Some("codex_pro"),
            ("gemini", "free" | "gemini_free") => Some("gemini_free"),
            ("gemini", "pro" | "ai_pro" | "gemini_pro" | "20") => Some("gemini_pro"),
            ("gemini", "ultra" | "ai_ultra" | "gemini_ultra" | "200") => Some("gemini_ultra"),
            ("gemini", "ultra_250" | "gemini_ultra_250" | "250") => Some("gemini_ultra_250"),
            _ => None,
        }
    });

    if let Some(usd) = req.monthly_usd {
        if !usd.is_finite() || usd < 0.0 || usd > 10_000.0 {
            return Err(QuotaReportError::Validation(
                "`monthly_usd` must be between 0 and 10000".into(),
            ));
        }
    }

    let now_utc = Utc::now();
    let reset_action = if let Some(ref raw_r) = req.reset_at {
        let trimmed = raw_r.trim();
        if trimmed.is_empty() {
            return Err(QuotaReportError::Validation("`reset_at` cannot be empty".into()));
        }
        let parsed = if let Ok(epoch) = trimmed.parse::<i64>() {
            DateTime::<Utc>::from_timestamp(epoch, 0)
        } else {
            DateTime::parse_from_rfc3339(trimmed)
                .ok()
                .map(|dt| dt.with_timezone(&Utc))
        }
        .ok_or_else(|| {
            QuotaReportError::Validation(format!("Invalid `reset_at` timestamp: `{trimmed}`"))
        })?;
        let (_, norm_next) = normalize_weekly_reset_anchor(parsed, now_utc, 7 * 86_400);
        let wd = norm_next.with_timezone(&Local).weekday().num_days_from_monday() as u8;
        QuotaResetAction::SetExact {
            reset_iso: norm_next.to_rfc3339(),
            weekday: wd,
        }
    } else if let Some(hrs) = req.reset_in_hours {
        if !hrs.is_finite() || hrs <= 0.0 || hrs > 168.0 {
            return Err(QuotaReportError::Validation(
                "`reset_in_hours` must be in (0, 168] hours".into(),
            ));
        }
        let dt = now_utc + ChronoDuration::seconds((hrs * 3600.0).round() as i64);
        let wd = dt.with_timezone(&Local).weekday().num_days_from_monday() as u8;
        QuotaResetAction::SetExact {
            reset_iso: dt.to_rfc3339(),
            weekday: wd,
        }
    } else if let Some(wd) = req.reset_weekday {
        if wd > 6 {
            return Err(QuotaReportError::Validation(
                "`reset_weekday` must be 0..=6 (Mon..Sun)".into(),
            ));
        }
        QuotaResetAction::SetWeekdayClearExact(wd)
    } else {
        QuotaResetAction::KeepExisting
    };

    Ok(ValidatedQuotaReport {
        provider: prov.to_string(),
        used_pct: pct,
        mapped_tier,
        raw_plan_tier: req.plan_tier.clone(),
        monthly_usd: req.monthly_usd,
        reset_action,
        source: req
            .source
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("mcp_report")
            .to_string(),
        note: req.note.clone(),
        now_utc,
    })
}

/// Measures weekly API-$ for a validated quota report strictly OUTSIDE the global config write lock (M15-03).
pub fn measure_validated_quota_api_usd(
    cfg_snapshot: &EquinoxConfig,
    validated: &ValidatedQuotaReport,
) -> f64 {
    let mut temp_cfg = cfg_snapshot.clone();
    let reset_iso: Option<String> = match &validated.reset_action {
        QuotaResetAction::KeepExisting => temp_cfg
            .weekly_quota
            .reported
            .get(&validated.provider)
            .and_then(|p| p.reset_at_iso.clone()),
        QuotaResetAction::SetExact { reset_iso, weekday } => {
            set_provider_reset_wd(&mut temp_cfg, &validated.provider, *weekday);
            Some(reset_iso.clone())
        }
        QuotaResetAction::SetWeekdayClearExact(wd) => {
            set_provider_reset_wd(&mut temp_cfg, &validated.provider, *wd);
            None
        }
    };
    measure_provider_weekly_api_usd(&temp_cfg, &validated.provider, reset_iso.as_deref())
}

/// H15-03 + H16-03 + H17-04 + M17-06: Applies a validated report under an interprocess file lock,
/// reloads the latest persisted config on disk (preventing standalone MCP fallback clobbers),
/// checks the composite monotonic provider revision (detecting concurrent price/tier/reset/quota
/// edits even when `reported_at` didn't change!), increments provider revision, saves atomically
/// to disk FIRST, commits `*cfg = candidate`, and invalidates caches before releasing locks.
pub fn apply_validated_quota_report(
    cfg: &mut EquinoxConfig,
    validated: ValidatedQuotaReport,
    api_usd_week: f64,
    expected_rev: &ProviderQuotaRevision,
) -> Result<ReportedQuotaSnapshot, QuotaReportError> {
    if cfg!(test) {
        return apply_validated_quota_report_inner(cfg, None, validated, api_usd_week, expected_rev);
    }
    let cfg_path = EquinoxConfig::config_path();
    crate::config::with_config_file_lock(|| {
        match apply_validated_quota_report_inner(
            cfg,
            Some(cfg_path.as_path()),
            validated,
            api_usd_week,
            expected_rev,
        ) {
            Ok(snap) => Ok(Ok(snap)),
            Err(e) => Ok(Err(e)),
        }
    })
    .map_err(|e| QuotaReportError::Persist(format!("Failed acquiring config file lock: {e}")))?
}

/// Testable / explicit-path core for interprocess lock + disk reload + revision check + atomic save.
pub fn apply_validated_quota_report_inner(
    cfg: &mut EquinoxConfig,
    persisted_path: Option<&std::path::Path>,
    validated: ValidatedQuotaReport,
    api_usd_week: f64,
    expected_rev: &ProviderQuotaRevision,
) -> Result<ReportedQuotaSnapshot, QuotaReportError> {
    let prov = &validated.provider;
    // Check in-memory revision first
    let mem_rev = capture_provider_quota_revision(cfg, prov);
    if &mem_rev != expected_rev {
        return Err(QuotaReportError::Conflict(format!(
            "Concurrent config/quota update detected for `{prov}` while scanning usage — retry sync."
        )));
    }
    // M17-06 + M18-02 + M20-05: Use fallible `try_exists()` under the interprocess lock so
    // metadata errors NEVER look like a missing file and bypass disk revision checking!
    let mut candidate = if let Some(path) = persisted_path {
        let exists = path.try_exists().map_err(|e| {
            QuotaReportError::Persist(format!(
                "Failed checking persisted config {}: {e}",
                path.display()
            ))
        })?;
        if exists {
            let disk_cfg = EquinoxConfig::load_from(path)
                .map_err(|e| QuotaReportError::Persist(format!("Failed reloading config: {e}")))?;
            let disk_rev = capture_provider_quota_revision(&disk_cfg, prov);
            if &disk_rev != expected_rev {
                *cfg = disk_cfg;
                EquinoxConfig::invalidate_quota_caches();
                return Err(QuotaReportError::Conflict(format!(
                    "Concurrent cross-process update detected on disk for `{prov}` — in-memory state refreshed; retry sync."
                )));
            }
            disk_cfg
        } else {
            cfg.clone()
        }
    } else {
        cfg.clone()
    };

    let prev_snap = candidate.weekly_quota.reported.get(prov).cloned();
    let prev_tier = match prov.as_str() {
        "claude" => candidate.weekly_quota.claude_tier.clone(),
        "codex" => candidate.weekly_quota.codex_tier.clone(),
        _ => candidate.weekly_quota.gemini_tier.clone(),
    };
    let prev_monthly = match prov.as_str() {
        "claude" => candidate.economics.claude_monthly_usd,
        "codex" => candidate.economics.codex_monthly_usd,
        _ => candidate.economics.gemini_monthly_usd,
    };

    if let Some(m) = validated.mapped_tier {
        candidate
            .weekly_quota
            .apply_provider_tier(prov, m, &mut candidate.economics);
    }
    if let Some(usd) = validated.monthly_usd {
        match prov.as_str() {
            "claude" => candidate.economics.claude_monthly_usd = usd,
            "codex" => candidate.economics.codex_monthly_usd = usd,
            _ => candidate.economics.gemini_monthly_usd = usd,
        }
    }

    let reset_iso = match validated.reset_action {
        QuotaResetAction::KeepExisting => prev_snap.as_ref().and_then(|p| p.reset_at_iso.clone()),
        QuotaResetAction::SetExact { reset_iso, weekday } => {
            set_provider_reset_wd(&mut candidate, prov, weekday);
            Some(reset_iso)
        }
        QuotaResetAction::SetWeekdayClearExact(wd) => {
            set_provider_reset_wd(&mut candidate, prov, wd);
            None
        }
    };

    let new_tier = match prov.as_str() {
        "claude" => candidate.weekly_quota.claude_tier.as_str(),
        "codex" => candidate.weekly_quota.codex_tier.as_str(),
        _ => candidate.weekly_quota.gemini_tier.as_str(),
    };
    let new_monthly = match prov.as_str() {
        "claude" => candidate.economics.claude_monthly_usd,
        "codex" => candidate.economics.codex_monthly_usd,
        _ => candidate.economics.gemini_monthly_usd,
    };
    // M16-02 + C17-CL-L03: Compare monthly prices using shared `config::usd_cents`!
    let plan_changed = prev_tier != new_tier
        || crate::config::usd_cents(prev_monthly) != crate::config::usd_cents(new_monthly);
    let calibrated = if validated.used_pct >= 4.0 && api_usd_week >= 2.0 {
        Some(((api_usd_week / (validated.used_pct as f64 / 100.0)) * 100.0).round() / 100.0)
    } else if !plan_changed {
        prev_snap.and_then(|p| p.calibrated_weekly_api_usd)
    } else {
        None
    };

    let snap = ReportedQuotaSnapshot {
        used_pct: validated.used_pct,
        reset_at_iso: reset_iso,
        reported_at: validated.now_utc.to_rfc3339(),
        source: validated.source,
        plan_type: validated.raw_plan_tier,
        api_usd_at_report: (api_usd_week * 100.0).round() / 100.0,
        calibrated_weekly_api_usd: calibrated,
        note: validated.note,
    };

    candidate.weekly_quota.reported.insert(prov.clone(), snap.clone());
    candidate.weekly_quota.bump_provider_revision(prov);
    if let Some(path) = persisted_path {
        candidate
            .save_to(path)
            .map_err(|e| QuotaReportError::Persist(format!("Failed saving config: {e}")))?;
    } else {
        candidate
            .save()
            .map_err(|e| QuotaReportError::Persist(format!("Failed saving config: {e}")))?;
    }
    *cfg = candidate;
    EquinoxConfig::invalidate_quota_caches();
    Ok(snap)
}

/// Synchronous convenience wrapper composing validate -> measure -> atomic apply+save (test helper).
#[cfg(test)]
pub fn report_provider_quota(
    _db: &Db,
    cfg: &mut EquinoxConfig,
    req: ReportQuotaReq,
) -> Result<ReportedQuotaSnapshot, QuotaReportError> {
    let validated = validate_quota_report(&req)?;
    let expected_rev = capture_provider_quota_revision(cfg, &validated.provider);
    let api_usd_week = measure_validated_quota_api_usd(cfg, &validated);
    apply_validated_quota_report(cfg, validated, api_usd_week, &expected_rev)
}

fn set_provider_reset_wd(cfg: &mut EquinoxConfig, prov: &str, wd: u8) {
    match prov {
        "claude" => cfg.weekly_quota.claude_reset_weekday = wd % 7,
        "codex" => cfg.weekly_quota.codex_reset_weekday = wd % 7,
        _ => cfg.weekly_quota.gemini_reset_weekday = wd % 7,
    }
}

fn measure_provider_weekly_api_usd(
    cfg: &EquinoxConfig,
    prov: &str,
    reset_iso: Option<&str>,
) -> f64 {
    if cfg!(test) {
        return 0.0;
    }
    let now_utc = Utc::now();
    let last_reset = reset_iso
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| normalize_weekly_reset_anchor(dt.with_timezone(&Utc), now_utc, 7 * 86_400).0)
        .unwrap_or_else(|| {
            let wd = match prov {
                "claude" => cfg.weekly_quota.claude_reset_weekday,
                "codex" => cfg.weekly_quota.codex_reset_weekday,
                _ => cfg.weekly_quota.gemini_reset_weekday,
            };
            crate::adaptive::weekly_reset_window(Local::now(), wd).0
        });
    crate::telemetry::compute_provider_window_api_usd(prov, last_reset).1
}

pub fn build_codex_live_req(live: &CodexLiveTelemetry) -> ReportQuotaReq {
    let tier = live.plan_type.as_deref().map(|p| match p {
        "pro" => "codex_pro".to_string(),
        "plus" => "codex_plus".to_string(),
        "free" => "codex_free".to_string(),
        other => other.to_string(),
    });
    ReportQuotaReq {
        provider: "codex".into(),
        weekly_used_pct: Some(live.used_percent),
        remaining_pct: None,
        reset_at: Some(live.resets_at_iso.clone()),
        reset_in_hours: None,
        reset_weekday: None,
        plan_tier: tier,
        monthly_usd: None,
        source: Some("codex_telemetry".into()),
        note: Some(format!(
            "Sincronizado da telemetria oficial Codex (janela {} min)",
            live.window_minutes
        )),
    }
}

pub fn apply_ask_providers_for_quota(
    db: &Db,
    cfg: &mut EquinoxConfig,
    tx: &broadcast::Sender<String>,
    live: Option<CodexLiveTelemetry>,
    precomputed_api_usd: Option<f64>,
    expected_codex_rev: &ProviderQuotaRevision,
) -> Result<Value, QuotaReportError> {
    let mut codex_synced: Option<CodexLiveTelemetry> = None;
    let mut skipped_older_live = false;
    if let Some(cx) = live {
        // M15-01 + M16-01: Shared freshness predicate protects BOTH user_calibrated & mcp_report!
        if reported_is_newer_than_codex_live(cfg.weekly_quota.reported.get("codex"), &cx) {
            skipped_older_live = true;
        } else {
            let req = build_codex_live_req(&cx);
            let validated = validate_quota_report(&req)?;
            let api_usd = precomputed_api_usd
                .unwrap_or_else(|| measure_validated_quota_api_usd(cfg, &validated));
            apply_validated_quota_report(cfg, validated, api_usd, expected_codex_rev)?;
            codex_synced = Some(cx);
        }
    }

    let mut asked = Vec::new();
    for (prov, label) in [("claude", "Claude"), ("gemini", "Antigravity / Gemini")] {
        let already = db
            .list_agent_messages(Some(prov), true, 12)
            .map(|list| list.iter().any(|m| m.subject.contains("equinox_report_quota")))
            .unwrap_or(false);
        if !already {
            let id = format!("msg_{}", &Uuid::new_v4().simple().to_string()[..12]);
            let body = format!(
                "Olá {label}! Para calibrar o Relay Semanal e o Otimizador de Planos do Equinox com dados 100% reais (sem estimativas), chame `equinox_report_quota(provider=\"{prov}\", weekly_used_pct=<0..100>, reset_weekday=<0=Seg..6=Dom>, plan_tier=<seu_plano>)` assim que souber sua cota atual (ex.: via `/usage` ou painel de créditos)."
            );
            let _ = db.insert_agent_message(&AgentMessage {
                id: id.clone(),
                from_provider: "equinox".into(),
                to_provider: prov.into(),
                project: "Equinox".into(),
                subject: "Solicitação de cota real (chame equinox_report_quota)".into(),
                body,
                thread_id: id,
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: Utc::now().to_rfc3339(),
            });
            asked.push(label.to_string());
        }
    }

    let _ = tx.send(json!({"type": "adaptive_updated", "action": "quota_sync"}).to_string());
    Ok(json!({
        "ok": true,
        "codex_synced": codex_synced,
        "skipped_older_codex_telemetry": skipped_older_live,
        "asked_via_mcp": asked,
        "message": if let Some(ref cx) = codex_synced {
            format!(
                "Codex sincronizado ao vivo ({:.0}% semanal real)! Pedido MCP `equinox_report_quota` enviado para Claude e Antigravity.",
                cx.used_percent
            )
        } else if skipped_older_live {
            "Calibração manual mais recente do Codex preservada. Pedido MCP `equinox_report_quota` enviado para Claude e Antigravity.".to_string()
        } else {
            "Pedido MCP `equinox_report_quota` enviado para Claude e Antigravity (e calibração rápida disponível nos cards).".to_string()
        }
    }))
}

/// Evaluates ALL 48 real tier combinations (`4 Claude × 3 Codex × 4 Gemini`) against the user's
/// REAL 30-day API-equivalent demand + Local GPU offload absorption + cross-provider spillover
/// + staggered weekly reset synergy to find the highest-value plan combinations for ANY budget!
#[cfg(test)]
pub fn compute_plan_portfolio_optimizer(
    db: &Db,
    cfg: &EquinoxConfig,
    allow_disk_scan: bool,
) -> PlanPortfolioOptimizer {
    let start_epoch = EquinoxConfig::quota_cache_epoch();
    compute_plan_portfolio_optimizer_with_epoch(db, cfg, allow_disk_scan, start_epoch)
}

/// H19-02: Requires the caller's original `start_epoch` (captured atomically alongside `cfg`)
/// so nested economics evaluation can NEVER recapture a newer epoch and publish stale prices!
pub fn compute_plan_portfolio_optimizer_with_epoch(
    db: &Db,
    cfg: &EquinoxConfig,
    allow_disk_scan: bool,
    start_epoch: u64,
) -> PlanPortfolioOptimizer {
    let tiers = all_plan_tiers();
    let claude_tiers: Vec<&PlanTierSpec> = tiers.iter().filter(|t| t.provider == "claude").collect();
    let codex_tiers: Vec<&PlanTierSpec> = tiers.iter().filter(|t| t.provider == "codex").collect();
    let gemini_tiers: Vec<&PlanTierSpec> = tiers.iter().filter(|t| t.provider == "gemini").collect();

    // Real 30d demand per provider (from fresh warm economics cache or epoch-guarded computation; zero disk scan in unit tests)
    let mut demand_by_prov: HashMap<&str, (f64, u64)> = HashMap::new();
    if allow_disk_scan {
        let econ_30 = crate::warm_cache::get("economics:30")
            .filter(|h| !h.stale && EquinoxConfig::quota_cache_epoch() == start_epoch)
            .and_then(|h| serde_json::from_value::<crate::economics::EconomicsReport>(h.value).ok())
            .unwrap_or_else(|| {
                crate::economics::compute_economics_report_cached_with_epoch(db, cfg, 30, start_epoch)
            });
        for p in &econ_30.providers {
            let key = crate::adaptive::normalize_provider(&p.provider);
            demand_by_prov.insert(key, (p.projected_30d_api_usd.max(0.0), p.tasks_count));
        }
    } else {
        demand_by_prov.insert("claude", (420.0, 80));
        demand_by_prov.insert("codex", (260.0, 50));
        demand_by_prov.insert("gemini", (180.0, 40));
    }

    let d_claude = demand_by_prov.get("claude").map(|x| x.0).unwrap_or(0.0);
    let d_codex = demand_by_prov.get("codex").map(|x| x.0).unwrap_or(0.0);
    let d_gemini = demand_by_prov.get("gemini").map(|x| x.0).unwrap_or(0.0);
    let total_demand = (d_claude + d_codex + d_gemini).max(1.0);

    // Local GPU offload + RTK filter + Context Compression realistic absorption %:
    // If local GPU model is configured, Equinox realistically absorbs ~22% of routine work (tests, mocks, diffs, summaries)
    let has_local_gpu = !cfg.local_engine.model.trim().is_empty();
    let local_gpu_offload_pct: u8 = if has_local_gpu { 22 } else { 0 };
    let offload_factor = 1.0 - (local_gpu_offload_pct as f64 / 100.0);
    let spillover_flex_pct: u8 = 35;
    let spill_frac = spillover_flex_pct as f64 / 100.0;

    let eff_c = d_claude * offload_factor;
    let eff_x = d_codex * offload_factor;
    let eff_g = d_gemini * offload_factor;
    let total_eff_demand = (eff_c + eff_x + eff_g).max(1.0);

    let cur_c_tier = tier_by_id_or_price("claude", &cfg.weekly_quota.claude_tier, cfg.economics.claude_monthly_usd);
    let cur_x_tier = tier_by_id_or_price("codex", &cfg.weekly_quota.codex_tier, cfg.economics.codex_monthly_usd);
    let cur_g_tier = tier_by_id_or_price("gemini", &cfg.weekly_quota.gemini_tier, cfg.economics.gemini_monthly_usd);
    let current_monthly_usd =
        cfg.economics.claude_monthly_usd + cfg.economics.codex_monthly_usd + cfg.economics.gemini_monthly_usd;

    let evaluate_combo = |ct: &PlanTierSpec, xt: &PlanTierSpec, gt: &PlanTierSpec| -> PlanComboEvaluation {
        let cost = ct.monthly_usd + xt.monthly_usd + gt.monthly_usd;

        // Direct coverage per provider + spillover of up to 35% of overflow onto sibling providers with spare capacity!
        let cov_c = eff_c.min(ct.monthly_api_capacity_usd);
        let cov_x = eff_x.min(xt.monthly_api_capacity_usd);
        let cov_g = eff_g.min(gt.monthly_api_capacity_usd);

        let spare_c = (ct.monthly_api_capacity_usd - cov_c).max(0.0);
        let spare_x = (xt.monthly_api_capacity_usd - cov_x).max(0.0);
        let spare_g = (gt.monthly_api_capacity_usd - cov_g).max(0.0);
        let total_spare = spare_c + spare_x + spare_g;

        let over_c = (eff_c - cov_c).max(0.0);
        let over_x = (eff_x - cov_x).max(0.0);
        let over_g = (eff_g - cov_g).max(0.0);
        let transferable_overflow = (over_c + over_x + over_g) * spill_frac;
        let spilled_covered = transferable_overflow.min(total_spare);

        let total_covered = (cov_c + cov_x + cov_g + spilled_covered).min(total_eff_demand);
        let coverage_pct = (((total_covered / total_eff_demand) * 100.0).round() as u8).min(100);

        let distinct_paid = [ct.monthly_usd, xt.monthly_usd, gt.monthly_usd]
            .iter()
            .filter(|&&u| u > 0.0)
            .count();

        // Multi-provider synergy: 3 paid providers unlock staggered weekly resets + best-of-breed roles
        let synergy = match distinct_paid {
            3 => 1.18,
            2 => 1.07,
            1 => 0.96,
            _ => 0.80,
        };
        let eff_roi = if cost > 0.0 {
            ((total_covered / cost) * 10.0).round() / 10.0
        } else {
            0.0
        };
        let cov_ratio = total_covered / total_eff_demand;
        // High score rewards strong real coverage per dollar spent (penalizing both severe under-coverage and overspending)
        let efficiency_score = ((cov_ratio.powf(1.35) * 100.0 * synergy)
            / ((cost / 60.0) + 0.85))
            .clamp(0.0, 999.0);

        let save_m = ((current_monthly_usd - cost) * 100.0).round() / 100.0;
        let label_pt = format!("Claude {} + Codex {} + Google {}", ct.name, xt.name, gt.name);
        let rationale_pt = if coverage_pct >= 95 && save_m >= 20.0 {
            format!(
                "Cobre {coverage_pct}% do seu volume real (com GPU local + relay) e economiza US$ {:.0}/mês (US$ {:.0}/ano) frente ao plano atual.",
                save_m,
                save_m * 12.0
            )
        } else if distinct_paid == 3 && cost <= 80.0 {
            format!(
                "Trio escalonado ({distinct_paid} resets/sem): cobre {coverage_pct}% do uso com força máxima por dólar ({eff_roi:.1}× ROI)."
            )
        } else if coverage_pct >= 95 {
            format!(
                "Cobertura total ({coverage_pct}%) para picos pesados paralelos nos 3 provedores ({eff_roi:.1}× ROI)."
            )
        } else {
            format!(
                "Cobre {coverage_pct}% da demanda real atual ({eff_roi:.1}× ROI) — ideal se intensificar offload na GPU local."
            )
        };

        PlanComboEvaluation {
            id: format!("{}+{}+{}", ct.id, xt.id, gt.id),
            label_pt,
            claude_tier: ct.id.clone(),
            claude_name: ct.name.clone(),
            claude_usd: ct.monthly_usd,
            codex_tier: xt.id.clone(),
            codex_name: xt.name.clone(),
            codex_usd: xt.monthly_usd,
            gemini_tier: gt.id.clone(),
            gemini_name: gt.name.clone(),
            gemini_usd: gt.monthly_usd,
            monthly_cost_usd: cost,
            coverage_pct,
            savings_vs_current_monthly_usd: save_m,
            savings_vs_current_annual_usd: (save_m * 12.0 * 100.0).round() / 100.0,
            effective_roi_multiplier: eff_roi,
            distinct_paid_providers: distinct_paid,
            efficiency_score: (efficiency_score * 10.0).round() / 10.0,
            rationale_pt,
            badge_pt: None,
        }
    };

    let mut all_combos: Vec<PlanComboEvaluation> = Vec::with_capacity(48);
    for ct in &claude_tiers {
        for xt in &codex_tiers {
            for gt in &gemini_tiers {
                all_combos.push(evaluate_combo(ct, xt, gt));
            }
        }
    }

    let mut current_eval = evaluate_combo(&cur_c_tier, &cur_x_tier, &cur_g_tier);
    current_eval.monthly_cost_usd = current_monthly_usd;
    current_eval.savings_vs_current_monthly_usd = 0.0;
    current_eval.savings_vs_current_annual_usd = 0.0;
    current_eval.badge_pt = Some("Seu plano atual".into());

    // 1. Best Value (Recommended): cheapest combo covering >= 90% of real demand (or highest coverage if demand > all tiers)
    let mut best_value = all_combos
        .iter()
        .filter(|c| c.coverage_pct >= 90)
        .min_by(|a, b| {
            a.monthly_cost_usd
                .partial_cmp(&b.monthly_cost_usd)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.distinct_paid_providers.cmp(&a.distinct_paid_providers))
                .then_with(|| b.coverage_pct.cmp(&a.coverage_pct))
        })
        .or_else(|| {
            all_combos.iter().max_by(|a, b| {
                a.coverage_pct
                    .cmp(&b.coverage_pct)
                    .then_with(|| {
                        a.monthly_cost_usd
                            .partial_cmp(&b.monthly_cost_usd)
                            .unwrap_or(std::cmp::Ordering::Equal)
                            .reverse()
                    })
            })
        })
        .cloned()
        .unwrap_or_else(|| current_eval.clone());
    best_value.badge_pt = Some("Recomendado (≥90% cobertura)".into());

    // 2. Leanest Viable: best combo at <= 50% of current spend (or <= $140) with >= 60% coverage (or highest efficiency <= $140)
    let budget_mid = (current_monthly_usd * 0.55).clamp(60.0, 260.0);
    let mut leanest_viable = all_combos
        .iter()
        .filter(|c| c.monthly_cost_usd > 0.0 && c.monthly_cost_usd <= budget_mid)
        .max_by(|a, b| {
            a.coverage_pct
                .cmp(&b.coverage_pct)
                .then_with(|| {
                    a.efficiency_score
                        .partial_cmp(&b.efficiency_score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        })
        .cloned()
        .unwrap_or_else(|| best_value.clone());
    leanest_viable.badge_pt = Some("Enxuto Inteligente".into());

    // 3. Max per Dollar (Smart Entry / Efficiency champion <= $120 — highlights 3×$20 = $60 vs 1×$100!)
    let mut max_per_dollar = all_combos
        .iter()
        .filter(|c| c.monthly_cost_usd >= 20.0 && c.monthly_cost_usd <= 120.0)
        .max_by(|a, b| {
            a.efficiency_score
                .partial_cmp(&b.efficiency_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .cloned()
        .unwrap_or_else(|| leanest_viable.clone());
    max_per_dollar.badge_pt = Some("Máximo por Dólar".into());

    // Build Pareto frontier: best combo at each distinct price point where coverage strictly improves
    let mut by_price: HashMap<i64, PlanComboEvaluation> = HashMap::new();
    for c in all_combos {
        let key = c.monthly_cost_usd.round() as i64;
        let replace = match by_price.get(&key) {
            None => true,
            Some(prev) => {
                c.coverage_pct > prev.coverage_pct
                    || (c.coverage_pct == prev.coverage_pct && c.efficiency_score > prev.efficiency_score)
            }
        };
        if replace {
            by_price.insert(key, c);
        }
    }
    let mut sorted_prices: Vec<PlanComboEvaluation> = by_price.into_values().collect();
    sorted_prices.sort_by(|a, b| {
        a.monthly_cost_usd
            .partial_cmp(&b.monthly_cost_usd)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut pareto_frontier = Vec::new();
    let mut best_cov_so_far: i16 = -1;
    for c in sorted_prices {
        if c.coverage_pct as i16 > best_cov_so_far || (c.monthly_cost_usd - 60.0).abs() < 1.0 {
            if c.coverage_pct as i16 > best_cov_so_far {
                best_cov_so_far = c.coverage_pct as i16;
            }
            pareto_frontier.push(c);
        }
    }

    let provider_demands = vec![
        ProviderDemandBrief {
            provider: "claude".into(),
            label: "Claude".into(),
            api_usd_30d: (d_claude * 100.0).round() / 100.0,
            share_pct: (((d_claude / total_demand) * 100.0).round() as u8).min(100),
            current_tier_id: cur_c_tier.id,
            current_monthly_usd: cfg.economics.claude_monthly_usd,
            tasks_30d: demand_by_prov.get("claude").map(|x| x.1).unwrap_or(0),
        },
        ProviderDemandBrief {
            provider: "codex".into(),
            label: "Codex".into(),
            api_usd_30d: (d_codex * 100.0).round() / 100.0,
            share_pct: (((d_codex / total_demand) * 100.0).round() as u8).min(100),
            current_tier_id: cur_x_tier.id,
            current_monthly_usd: cfg.economics.codex_monthly_usd,
            tasks_30d: demand_by_prov.get("codex").map(|x| x.1).unwrap_or(0),
        },
        ProviderDemandBrief {
            provider: "gemini".into(),
            label: "Antigravity / Gemini".into(),
            api_usd_30d: (d_gemini * 100.0).round() / 100.0,
            share_pct: (((d_gemini / total_demand) * 100.0).round() as u8).min(100),
            current_tier_id: cur_g_tier.id,
            current_monthly_usd: cfg.economics.gemini_monthly_usd,
            tasks_30d: demand_by_prov.get("gemini").map(|x| x.1).unwrap_or(0),
        },
    ];

    let summary_pt = if best_value.savings_vs_current_monthly_usd >= 20.0 {
        format!(
            "Com seu volume real de US$ {:.0}/30d + {}% absorvidos pela GPU local, o combo ótimo sai por US$ {:.0}/mês ({} — cobre {}% da demanda e poupa US$ {:.0}/mês / US$ {:.0}/ano!).",
            total_demand,
            local_gpu_offload_pct,
            best_value.monthly_cost_usd,
            best_value.label_pt,
            best_value.coverage_pct,
            best_value.savings_vs_current_monthly_usd,
            best_value.savings_vs_current_annual_usd
        )
    } else {
        format!(
            "Seu volume real (US$ {:.0}/30d em API) justifica planos altos — mesmo assim, o slider abaixo mostra o combo ótimo para qualquer teto mensal entre US$ 20 e US$ 600.",
            total_demand
        )
    };

    PlanPortfolioOptimizer {
        generated_at: Utc::now().to_rfc3339(),
        measured_30d_api_usd: (total_demand * 100.0).round() / 100.0,
        local_gpu_offload_potential_pct: local_gpu_offload_pct,
        spillover_flex_pct,
        current_monthly_usd,
        current_coverage_pct: current_eval.coverage_pct,
        tiers_catalog: tiers,
        provider_demands,
        current_eval,
        best_value,
        leanest_viable,
        max_per_dollar,
        pareto_frontier,
        summary_pt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_codex_weekly_rate_limits_json() {
        let sample = r#"{"timestamp":"2026-12-16T19:01:17Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"codex","primary":{"used_percent":12.0,"window_minutes":10080,"resets_at":1797979808},"secondary":null,"plan_type":"pro"}}}"#;
        let parsed = extract_codex_rate_limits_from_line(sample, std::time::SystemTime::now()).unwrap();
        assert!((parsed.used_percent - 12.0).abs() < 0.01);
        assert_eq!(parsed.window_minutes, 10080);
        assert_eq!(parsed.resets_at_epoch, 1797979808);
        assert_eq!(parsed.plan_type.as_deref(), Some("pro"));
    }

    #[test]
    fn report_quota_validates_inputs_and_never_touches_real_config() {
        let dir = std::env::temp_dir().join(format!("equinox_port_rem_{}", Uuid::new_v4()));
        let db = Db::open(&dir.join("test.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        let snap = report_provider_quota(
            &db,
            &mut cfg,
            ReportQuotaReq {
                provider: "gemini".into(),
                weekly_used_pct: None,
                remaining_pct: Some(73.0),
                reset_at: None,
                reset_in_hours: Some(132.0),
                reset_weekday: None,
                plan_tier: Some("gemini_ultra".into()),
                monthly_usd: None,
                source: Some("user_calibrated".into()),
                note: None,
            },
        )
        .expect("valid remaining_pct + reset_in_hours");
        assert!((snap.used_pct - 27.0).abs() < 0.01);
        assert!(snap.reset_at_iso.is_some());

        // C14-01: Explicit save_to writes ONLY to isolated temp path
        let isolated_cfg = dir.join("isolated_config.toml");
        cfg.save_to(&isolated_cfg).unwrap();
        assert!(isolated_cfg.is_file());

        // M14-05: Reject invalid provider, missing pct, conflicting pct, or >168h reset
        assert!(report_provider_quota(
            &db,
            &mut cfg,
            ReportQuotaReq {
                provider: "unknown_ai".into(),
                weekly_used_pct: Some(10.0),
                remaining_pct: None,
                reset_at: None,
                reset_in_hours: None,
                reset_weekday: None,
                plan_tier: None,
                monthly_usd: None,
                source: None,
                note: None,
            }
        )
        .is_err());
        assert!(report_provider_quota(
            &db,
            &mut cfg,
            ReportQuotaReq {
                provider: "claude".into(),
                weekly_used_pct: None,
                remaining_pct: None,
                reset_at: None,
                reset_in_hours: None,
                reset_weekday: None,
                plan_tier: None,
                monthly_usd: None,
                source: None,
                note: None,
            }
        )
        .is_err());
        // H15-03: Failed request with valid plan_tier + invalid reset_in_hours MUST NOT mutate cfg!
        let tier_before = cfg.weekly_quota.claude_tier.clone();
        let usd_before = cfg.economics.claude_monthly_usd;
        assert!(report_provider_quota(
            &db,
            &mut cfg,
            ReportQuotaReq {
                provider: "claude".into(),
                weekly_used_pct: Some(50.0),
                remaining_pct: None,
                reset_at: None,
                reset_in_hours: Some(180.0),
                reset_weekday: None,
                plan_tier: Some("claude_pro".into()),
                monthly_usd: Some(20.0),
                source: None,
                note: None,
            }
        )
        .is_err());
        assert_eq!(cfg.weekly_quota.claude_tier, tier_before);
        assert!((cfg.economics.claude_monthly_usd - usd_before).abs() < 0.001);

        // M15-01: Daily (1440-min) primary window must NEVER beat weekly (10080-min) secondary window!
        let mixed_win = r#"{"timestamp":"2026-12-16T19:01:17Z","payload":{"rate_limits":{"primary":{"used_percent":99.0,"window_minutes":1440,"resets_at":1797979808},"secondary":{"used_percent":22.0,"window_minutes":10080,"resets_at":1798500000},"plan_type":"pro"}}}"#;
        let picked = extract_codex_rate_limits_from_line(mixed_win, std::time::SystemTime::now()).unwrap();
        assert_eq!(picked.window_minutes, 10080);
        assert!((picked.used_percent - 22.0).abs() < 0.01);

        // H14-05: O(1) normalize_weekly_reset_anchor guarantees last_utc <= now_utc < next_utc
        let now = Utc::now();
        let future_180h = now + ChronoDuration::hours(180);
        let (last_u, next_u) = normalize_weekly_reset_anchor(future_180h, now, 7 * 86_400);
        assert!(last_u <= now && now < next_u);
        assert_eq!((next_u - last_u).num_seconds(), 7 * 86_400);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn portfolio_optimizer_evaluates_pareto_frontier_across_48_combos() {
        let dir = std::env::temp_dir().join(format!("equinox_port_{}", Uuid::new_v4()));
        let db = Db::open(&dir.join("test.db")).unwrap();
        let cfg = EquinoxConfig::default();
        let opt = compute_plan_portfolio_optimizer(&db, &cfg, false);
        assert!(!opt.pareto_frontier.is_empty());
        assert_eq!(opt.provider_demands.len(), 3);
        assert!(opt.tiers_catalog.len() >= 10);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cycle18_provider_revision_and_cross_process_disk_conflict_guards() {
        let dir = std::env::temp_dir().join(format!("eq_c18_rev_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.toml");

        let mut cfg = EquinoxConfig::default();
        cfg.save_to(&cfg_path).unwrap();

        // H17-04: Capture revision before a concurrent price-only edit (reported_at stays None!)
        let stale_rev = capture_provider_quota_revision(&cfg, "claude");
        let _ = crate::adaptive::update_weekly_quota_config(
            &mut cfg,
            crate::adaptive::UpdateWeeklyQuotaReq {
                plan_bundle: None,
                claude_tier: None,
                codex_tier: None,
                gemini_tier: None,
                claude_reset_weekday: None,
                codex_reset_weekday: None,
                gemini_reset_weekday: None,
                claude_weekly_cap: None,
                codex_weekly_cap: None,
                gemini_weekly_cap: None,
                claude_monthly_usd: Some(99.50),
                codex_monthly_usd: None,
                gemini_monthly_usd: None,
            },
        )
        .unwrap();
        let validated = validate_quota_report(&ReportQuotaReq {
            provider: "claude".into(),
            weekly_used_pct: Some(45.0),
            remaining_pct: None,
            reset_at: None,
            reset_in_hours: None,
            reset_weekday: None,
            plan_tier: None,
            monthly_usd: None,
            source: Some("user_calibrated".into()),
            note: None,
        })
        .unwrap();
        let err = apply_validated_quota_report(&mut cfg, validated.clone(), 30.0, &stale_rev)
            .expect_err("Concurrent price edit without reported_at change MUST trigger Conflict!");
        assert!(matches!(err, QuotaReportError::Conflict(_)));

        // M17-06 + M18-02 + L18-02: Real locked competing disk writers + conflict refreshes in-memory state so retry succeeds!
        let lock_path = cfg_path.with_extension("toml.lock");
        let mut proc_a = EquinoxConfig::load_from(&cfg_path).unwrap();
        let mut proc_b = EquinoxConfig::load_from(&cfg_path).unwrap();
        let rev_a = capture_provider_quota_revision(&proc_a, "codex");
        let rev_b = capture_provider_quota_revision(&proc_b, "codex");
        let val_b = validate_quota_report(&ReportQuotaReq {
            provider: "codex".into(),
            weekly_used_pct: Some(52.0),
            remaining_pct: None,
            reset_at: None,
            reset_in_hours: None,
            reset_weekday: None,
            plan_tier: None,
            monthly_usd: None,
            source: Some("mcp_report".into()),
            note: None,
        })
        .unwrap();
        crate::config::with_file_lock(&lock_path, || {
            apply_validated_quota_report_inner(&mut proc_b, Some(&cfg_path), val_b, 20.0, &rev_b)
                .map_err(|e| anyhow::anyhow!("{e:?}"))
        })
        .expect("Process B locked save succeeds");
        let val_a = validate_quota_report(&ReportQuotaReq {
            provider: "codex".into(),
            weekly_used_pct: Some(40.0),
            remaining_pct: None,
            reset_at: None,
            reset_in_hours: None,
            reset_weekday: None,
            plan_tier: None,
            monthly_usd: None,
            source: Some("mcp_report".into()),
            note: None,
        })
        .unwrap();
        let cross_err = crate::config::with_file_lock(&lock_path, || {
            Ok(apply_validated_quota_report_inner(
                &mut proc_a,
                Some(&cfg_path),
                val_a.clone(),
                20.0,
                &rev_a,
            ))
        })
        .unwrap()
        .expect_err("Stale Process A MUST hit disk Conflict instead of clobbering Process B!");
        assert!(matches!(cross_err, QuotaReportError::Conflict(_)));
        // M18-02: After Conflict, `proc_a` MUST have refreshed to Process B's disk revision so retry succeeds!
        let refreshed_rev_a = capture_provider_quota_revision(&proc_a, "codex");
        assert_eq!(refreshed_rev_a, capture_provider_quota_revision(&proc_b, "codex"));
        crate::config::with_file_lock(&lock_path, || {
            apply_validated_quota_report_inner(
                &mut proc_a,
                Some(&cfg_path),
                val_a,
                20.0,
                &refreshed_rev_a,
            )
            .map_err(|e| anyhow::anyhow!("{e:?}"))
        })
        .expect("Retry after Conflict refresh MUST succeed!");

        // M17-01: Serialized epoch publish guard blocks stale publication after invalidation
        let ep0 = EquinoxConfig::quota_cache_epoch();
        EquinoxConfig::invalidate_quota_caches();
        let mut published_stale = false;
        assert!(!EquinoxConfig::publish_if_quota_epoch(ep0, || {
            published_stale = true;
        }));
        assert!(!published_stale);
        let ep1 = EquinoxConfig::quota_cache_epoch();
        let mut published_fresh = false;
        assert!(EquinoxConfig::publish_if_quota_epoch(ep1, || {
            published_fresh = true;
        }));
        assert!(published_fresh);

        // L19-02: Real 2-OS-process competing quota writers synchronized on an isolated config.toml:
        // both capture revision 0 BEFORE barrier, race under `with_file_lock`, proving 1 commits
        // cleanly and 1 hits `Conflict`, refreshes in-memory state, and succeeds on retry!
        let race_cfg_path = dir.join("race_config.toml");
        let base_race_cfg = EquinoxConfig::default();
        base_race_cfg.save_to(&race_cfg_path).unwrap();
        let ready_a = dir.join("race_ready_a.flag");
        let ready_b = dir.join("race_ready_b.flag");
        let go_flag = dir.join("race_go.flag");
        let res_a = dir.join("race_res_a.txt");
        let res_b = dir.join("race_res_b.txt");
        let exe = std::env::current_exe().expect("current test exe");
        let spawn_racer = |pct: &str, ready: &std::path::Path, out: &std::path::Path| {
            std::process::Command::new(&exe)
                .args(["--exact", "portfolio::tests::cycle20_quota_race_worker", "--nocapture"])
                .env("EQUINOX_TEST_QUOTA_RACE_CFG", &race_cfg_path)
                .env("EQUINOX_TEST_QUOTA_RACE_READY", ready)
                .env("EQUINOX_TEST_QUOTA_RACE_GO", &go_flag)
                .env("EQUINOX_TEST_QUOTA_RACE_OUT", out)
                .env("EQUINOX_TEST_QUOTA_RACE_PCT", pct)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn quota race worker process")
        };
        let mut child_a = spawn_racer("44", &ready_a, &res_a);
        let mut child_b = spawn_racer("66", &ready_b, &res_b);
        let t_wait = std::time::Instant::now();
        while (!ready_a.try_exists().unwrap_or(false) || !ready_b.try_exists().unwrap_or(false))
            && t_wait.elapsed() < std::time::Duration::from_secs(10)
        {
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert!(
            ready_a.try_exists().unwrap() && ready_b.try_exists().unwrap(),
            "Both OS racer processes must reach barrier"
        );
        std::fs::write(&go_flag, "go").unwrap();
        assert!(child_a.wait().unwrap().success(), "Racer A must exit cleanly");
        assert!(child_b.wait().unwrap().success(), "Racer B must exit cleanly");
        let oa = std::fs::read_to_string(&res_a).unwrap();
        let ob = std::fs::read_to_string(&res_b).unwrap();
        let mut outcomes = vec![oa.trim().to_string(), ob.trim().to_string()];
        outcomes.sort();
        assert_eq!(
            outcomes,
            vec!["CONFLICT_THEN_RETRY_OK".to_string(), "FIRST_COMMIT_OK".to_string()],
            "Exactly one OS process must commit first and the other must hit Conflict, refresh, and succeed on retry!"
        );
        let final_race_cfg = EquinoxConfig::load_from(&race_cfg_path).unwrap();
        assert_eq!(
            final_race_cfg.weekly_quota.provider_revision("codex"),
            2,
            "Both serialized quota transactions must persist monotonically (revision 2)"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cycle20_quota_race_worker() {
        let Ok(cfg_str) = std::env::var("EQUINOX_TEST_QUOTA_RACE_CFG") else {
            return;
        };
        let cfg_path = std::path::PathBuf::from(cfg_str);
        let lock_path = cfg_path.with_extension("toml.lock");
        let ready_path = std::env::var("EQUINOX_TEST_QUOTA_RACE_READY").unwrap();
        let go_path = std::path::PathBuf::from(std::env::var("EQUINOX_TEST_QUOTA_RACE_GO").unwrap());
        let out_path = std::env::var("EQUINOX_TEST_QUOTA_RACE_OUT").unwrap();
        let pct: f32 = std::env::var("EQUINOX_TEST_QUOTA_RACE_PCT").unwrap().parse().unwrap();

        let mut local_cfg = EquinoxConfig::load_from(&cfg_path).unwrap();
        let expected_rev = capture_provider_quota_revision(&local_cfg, "codex");
        let validated = validate_quota_report(&ReportQuotaReq {
            provider: "codex".into(),
            weekly_used_pct: Some(pct),
            remaining_pct: None,
            reset_at: None,
            reset_in_hours: None,
            reset_weekday: None,
            plan_tier: None,
            monthly_usd: None,
            source: Some("mcp_report".into()),
            note: None,
        })
        .unwrap();

        std::fs::write(&ready_path, "ready").unwrap();
        let t0 = std::time::Instant::now();
        while !go_path.try_exists().unwrap_or(false) && t0.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(go_path.try_exists().unwrap(), "Barrier go signal must arrive");

        let first = crate::config::with_file_lock(&lock_path, || {
            Ok(apply_validated_quota_report_inner(
                &mut local_cfg,
                Some(&cfg_path),
                validated.clone(),
                25.0,
                &expected_rev,
            ))
        })
        .unwrap();

        match first {
            Ok(_) => {
                std::fs::write(&out_path, "FIRST_COMMIT_OK").unwrap();
            }
            Err(QuotaReportError::Conflict(_)) => {
                let refreshed_rev = capture_provider_quota_revision(&local_cfg, "codex");
                assert_ne!(
                    refreshed_rev, expected_rev,
                    "In-memory config MUST have refreshed on disk Conflict!"
                );
                crate::config::with_file_lock(&lock_path, || {
                    apply_validated_quota_report_inner(
                        &mut local_cfg,
                        Some(&cfg_path),
                        validated,
                        25.0,
                        &refreshed_rev,
                    )
                    .map_err(|e| anyhow::anyhow!("{e:?}"))
                })
                .expect("Retry after Conflict refresh MUST succeed!");
                std::fs::write(&out_path, "CONFLICT_THEN_RETRY_OK").unwrap();
            }
            Err(other) => panic!("Unexpected quota race error: {other:?}"),
        }
    }
}
