use crate::db::{Db, NewMemory, NewSessionHandoff, SessionHandoff};
use anyhow::{Result, anyhow};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use tokio::sync::broadcast;
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderUsageMetric {
    pub provider: String, // "claude" | "codex" | "gemini" | "local"
    pub label: String,
    pub sessions_count: u64,
    pub active_now_count: u64,
    pub top_model: Option<String>,
    pub input_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    /// Fresh input + cache writes + output (excludes cheap/free cache hits)
    pub billable_tokens: u64,
    pub total_tokens: u64,
    pub tokens_saved: u64,
    pub work_orders_offloaded: u64,
    pub mcp_context_calls: u64,
    /// Percentage of billable workload saved via Equinox offload & shared context
    pub savings_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderMetricsReport {
    pub window_days: u32,
    pub updated_at: String,
    pub total_billable_tokens: u64,
    pub total_cache_tokens: u64,
    pub total_local_tokens: u64,
    pub total_tokens_saved: u64,
    pub overall_savings_pct: f64,
    pub providers: Vec<ProviderUsageMetric>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveSession {
    pub id: String,
    pub provider: String, // "claude" | "codex" | "gemini"
    pub session_id: String,
    pub source_path: String,
    pub project: String,
    pub repo_path: Option<String>,
    pub is_worktree: bool,
    pub git_branch: Option<String>,
    pub git_head: Option<String>,
    pub dirty_files_count: usize,
    pub dirty_files_preview: Vec<String>,
    /// H16-04: Complete dirty-file list (up to 512) for collision lease coverage; omitted from JSON!
    #[serde(skip_serializing, default)]
    pub dirty_files_all: Vec<String>,
    /// M20-03: Surfaced explicitly when Git root or dirty-file discovery fails, so telemetry never
    /// misrepresents an errored/indeterminate checkout as a clean working tree.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub git_discovery_error: Option<String>,
    pub title: String,
    pub recent_user_goal: String,
    pub last_summary: String,
    pub model: Option<String>,
    pub billable_tokens: u64,
    pub output_tokens: u64,
    pub cache_tokens: u64,
    pub last_active_at: String,
    pub is_active_now: bool,
    /// M27-04: Authoritative structured read-only flag derived exclusively from provider
    /// sandbox/permission metadata (Claude latest `permissionMode == "plan"`, Codex latest
    /// `turn_context.payload.sandbox_policy.type == "read-only"`). Conservatively `false`
    /// whenever write capability is uncertain!
    #[serde(default)]
    pub is_read_only: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CaptureHandoffReq {
    /// Optional discovered live session id (e.g. "codex:01a2...", "claude:146d...", "gemini:6312...")
    pub live_session_id: Option<String>,
    pub source_provider: Option<String>,
    pub source_session_id: Option<String>,
    pub target_provider: Option<String>,
    pub project: Option<String>,
    pub repo_path: Option<String>,
    pub title: Option<String>,
    pub objective: Option<String>,
    pub completed_summary: Option<String>,
    pub pending_next_steps: Option<String>,
    #[serde(default)]
    pub touched_files: Vec<String>,
    #[serde(default)]
    pub auto_wip_commit: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct GitSnapshot {
    pub git_root: Option<String>,
    pub is_worktree: bool,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub recent_commits: Vec<String>,
    pub dirty_files: Vec<String>,
    /// M19-01: Surfaced explicitly when `git status -z` fails or encounters unrepresentable paths,
    /// so an invalid checkout snapshot is never silently presented as a clean tree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dirty_discovery_error: Option<String>,
    pub diff_stat: Option<String>,
}

static METRICS_CACHE: OnceLock<Mutex<HashMap<u32, (Instant, ProviderMetricsReport)>>> =
    OnceLock::new();
static GRANULAR_CACHE: OnceLock<Mutex<HashMap<u32, (Instant, GranularUsageReport)>>> =
    OnceLock::new();
static GRANULAR_SCAN_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static WINDOW_USD_CACHE: OnceLock<Mutex<HashMap<(String, i64), (Instant, (u64, f64))>>> =
    OnceLock::new();

pub fn invalidate_metrics_cache() {
    if let Some(m) = METRICS_CACHE.get() {
        if let Ok(mut g) = m.lock() {
            g.clear();
        }
    }
    if let Some(m) = GRANULAR_CACHE.get() {
        if let Ok(mut g) = m.lock() {
            g.clear();
        }
    }
    if let Some(m) = WINDOW_USD_CACHE.get() {
        if let Ok(mut g) = m.lock() {
            g.clear();
        }
    }
}

/// C15-CL-L05: Canonical API-equivalent USD per 1M tokens rate table shared across weekly
/// quota accounting and granular reports (`(input_and_cache_write, cache_read, output)`).
pub fn provider_api_rates_usd_per_1m(provider: &str) -> (f64, f64, f64) {
    match crate::adaptive::normalize_provider(provider) {
        "claude" => (3.00, 0.30, 15.00),
        "codex" => (2.50, 0.625, 10.00),
        _ => (1.25, 0.3125, 10.00),
    }
}

pub fn estimate_provider_api_usd(
    provider: &str,
    input_plus_cache_write: u64,
    cache_read: u64,
    output: u64,
) -> f64 {
    let (in_p, cr_p, out_p) = provider_api_rates_usd_per_1m(provider);
    (input_plus_cache_write as f64 / 1_000_000.0) * in_p
        + (cache_read as f64 / 1_000_000.0) * cr_p
        + (output as f64 / 1_000_000.0) * out_p
}

/// H15-06 + H16-05: Parses a strictly valid non-future RFC3339 timestamp (`<= upper_bound`).
/// Returns `None` for missing, malformed, or future timestamps so invalid events NEVER update state!
fn parse_bounded_timestamp(ts_str: Option<&str>, upper_bound: DateTime<Utc>) -> Option<DateTime<Utc>> {
    ts_str
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .filter(|u| *u <= upper_bound)
}

/// H15-06: Strict bounded RFC3339 timestamp predicate shared across ALL usage & granular parsers.
/// Rejects missing, malformed, pre-cutoff, AND future (`> upper_bound`) timestamps!
fn ts_strictly_in_window(
    ts_str: Option<&str>,
    cutoff: DateTime<Utc>,
    upper_bound: DateTime<Utc>,
) -> bool {
    parse_bounded_timestamp(ts_str, upper_bound)
        .map(|u| u >= cutoff)
        .unwrap_or(false)
}

/// H14-06 + H15-06 + H16-05: Exact event-timestamp-filtered billable tokens & API-equivalent USD strictly
/// inside `[since_utc, now + 60s]`, keyed by full sub-second reset nanosecond precision!
pub fn compute_provider_window_api_usd(provider: &str, since_utc: DateTime<Utc>) -> (u64, f64) {
    if cfg!(test) {
        return (0, 0.0);
    }
    let prov = crate::adaptive::normalize_provider(provider).to_string();
    let exact_key = since_utc
        .timestamp_nanos_opt()
        .unwrap_or_else(|| since_utc.timestamp().saturating_mul(1_000_000_000));
    let cache = WINDOW_USD_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(g) = cache.lock() {
        if let Some((at, val)) = g.get(&(prov.clone(), exact_key)) {
            if at.elapsed().as_secs() < 20 {
                return *val;
            }
        }
    }
    let active_cutoff = Utc::now() - Duration::minutes(20);
    let m = match prov.as_str() {
        "claude" => scan_claude_metrics(since_utc, active_cutoff),
        "codex" => scan_codex_metrics(since_utc, active_cutoff),
        _ => scan_gemini_metrics(since_utc, active_cutoff),
    };
    let inp_tok = m.input_tokens.saturating_add(m.cache_write_tokens);
    let usd = estimate_provider_api_usd(&prov, inp_tok, m.cache_read_tokens, m.output_tokens);
    let res = (m.billable_tokens, (usd * 100.0).round() / 100.0);
    if let Ok(mut g) = cache.lock() {
        if g.len() > 64 {
            g.clear();
        }
        g.insert((prov, exact_key), (Instant::now(), res));
    }
    res
}

/// Computes per-provider real token consumption (from local Claude/Codex/Antigravity session logs)
/// alongside exact Equinox offload & shared-context token savings from SQLite.
pub fn compute_provider_metrics(db: &Db, window_days: u32) -> ProviderMetricsReport {
    let days = window_days.clamp(1, 90);
    let cache = METRICS_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some((at, rep)) = guard.get(&days) {
            if at.elapsed().as_secs() < 15 {
                return rep.clone();
            }
        }
    }

    let cutoff = Utc::now() - Duration::days(days as i64);
    let cutoff_iso = cutoff.to_rfc3339();
    let active_cutoff = Utc::now() - Duration::minutes(20);

    let mut claude = scan_claude_metrics(cutoff, active_cutoff);
    let mut codex = scan_codex_metrics(cutoff, active_cutoff);
    let mut gemini = scan_gemini_metrics(cutoff, active_cutoff);
    let mut local = ProviderUsageMetric {
        provider: "local".into(),
        label: "IA Local (PC)".into(),
        sessions_count: 0,
        active_now_count: 0,
        top_model: Some("GPU Local ($0)".into()),
        input_tokens: 0,
        cache_write_tokens: 0,
        cache_read_tokens: 0,
        output_tokens: 0,
        billable_tokens: 0,
        total_tokens: 0,
        tokens_saved: 0,
        work_orders_offloaded: 0,
        mcp_context_calls: 0,
        savings_pct: 100.0,
    };

    if let Ok(rows) = db.provider_savings_since(&cutoff_iso) {
        for r in rows {
            match r.provider.as_str() {
                "claude" => {
                    claude.tokens_saved += r.tokens_saved.max(0) as u64;
                    claude.work_orders_offloaded += r.work_orders_offloaded.max(0) as u64;
                    claude.mcp_context_calls += r.mcp_context_calls.max(0) as u64;
                }
                "codex" => {
                    codex.tokens_saved += r.tokens_saved.max(0) as u64;
                    codex.work_orders_offloaded += r.work_orders_offloaded.max(0) as u64;
                    codex.mcp_context_calls += r.mcp_context_calls.max(0) as u64;
                }
                "gemini" => {
                    gemini.tokens_saved += r.tokens_saved.max(0) as u64;
                    gemini.work_orders_offloaded += r.work_orders_offloaded.max(0) as u64;
                    gemini.mcp_context_calls += r.mcp_context_calls.max(0) as u64;
                }
                "local" => {
                    let loc = r.local_tokens_used.max(0) as u64;
                    local.input_tokens = loc;
                    local.billable_tokens = loc;
                    local.total_tokens = loc;
                    local.tokens_saved += r.tokens_saved.max(0) as u64;
                }
                _ => {}
            }
        }
    }

    for p in [&mut claude, &mut codex, &mut gemini] {
        let denom = p.billable_tokens + p.tokens_saved;
        p.savings_pct = if denom > 0 {
            ((p.tokens_saved as f64) / (denom as f64) * 1000.0).round() / 10.0
        } else {
            0.0
        };
    }

    let total_billable = claude.billable_tokens + codex.billable_tokens + gemini.billable_tokens;
    let total_cache = claude.cache_read_tokens + codex.cache_read_tokens + gemini.cache_read_tokens;
    let total_local = local.total_tokens;
    let total_saved = claude.tokens_saved + codex.tokens_saved + gemini.tokens_saved + local.tokens_saved;
    let overall_denom = total_billable + total_saved;
    let overall_pct = if overall_denom > 0 {
        ((total_saved as f64) / (overall_denom as f64) * 1000.0).round() / 10.0
    } else {
        0.0
    };

    let report = ProviderMetricsReport {
        window_days: days,
        updated_at: Utc::now().to_rfc3339(),
        total_billable_tokens: total_billable,
        total_cache_tokens: total_cache,
        total_local_tokens: total_local,
        total_tokens_saved: total_saved,
        overall_savings_pct: overall_pct,
        providers: vec![claude, codex, gemini, local],
    };

    if let Ok(mut guard) = cache.lock() {
        guard.insert(days, (Instant::now(), report.clone()));
    }
    report
}

// ---------- CLAUDE CODE METRICS ----------

fn scan_claude_metrics(cutoff: DateTime<Utc>, active_cutoff: DateTime<Utc>) -> ProviderUsageMetric {
    let mut metric = ProviderUsageMetric {
        provider: "claude".into(),
        label: "Claude".into(),
        sessions_count: 0,
        active_now_count: 0,
        top_model: None,
        input_tokens: 0,
        cache_write_tokens: 0,
        cache_read_tokens: 0,
        output_tokens: 0,
        billable_tokens: 0,
        total_tokens: 0,
        tokens_saved: 0,
        work_orders_offloaded: 0,
        mcp_context_calls: 0,
        savings_pct: 0.0,
    };
    let Some(home) = dirs::home_dir() else {
        return metric;
    };
    let root = home.join(".claude").join("projects");
    if !root.is_dir() {
        return metric;
    }

    let mut model_counts: HashMap<String, u64> = HashMap::new();
    for entry in WalkDir::new(&root).max_depth(3).into_iter().flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        let Some(mtime) = file_mtime_utc(path) else {
            continue;
        };
        if mtime < cutoff {
            continue;
        }
        let Ok((inp, cw, cr, out, top_m)) = parse_claude_file_usage(path, cutoff) else {
            continue;
        };
        if inp + cw + cr + out > 0 {
            metric.sessions_count += 1;
            if mtime >= active_cutoff {
                metric.active_now_count += 1;
            }
            metric.input_tokens += inp;
            metric.cache_write_tokens += cw;
            metric.cache_read_tokens += cr;
            metric.output_tokens += out;
            if let Some(m) = top_m {
                *model_counts.entry(m).or_default() += 1;
            }
        }
    }

    metric.billable_tokens = metric.input_tokens + metric.cache_write_tokens + metric.output_tokens;
    metric.total_tokens = metric.billable_tokens + metric.cache_read_tokens;
    metric.top_model = model_counts
        .into_iter()
        .max_by_key(|(_, c)| *c)
        .map(|(m, _)| m);
    metric
}

fn parse_claude_file_usage(
    path: &Path,
    cutoff: DateTime<Utc>,
) -> Result<(u64, u64, u64, u64, Option<String>)> {
    let file = File::open(path)?;
    let reader = BufReader::with_capacity(64 * 1024, file);
    // Deduplicate streaming chunks by message.id (keep highest output/latest chunk)
    let mut by_msg: HashMap<String, (u64, u64, u64, u64)> = HashMap::new();
    let mut anon_idx: u64 = 0;
    let mut last_model: Option<String> = None;

    let upper_bound = Utc::now() + Duration::seconds(60);
    for line in reader.lines().flatten() {
        if !line.contains("\"output_tokens\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if !ts_strictly_in_window(v.get("timestamp").and_then(|x| x.as_str()), cutoff, upper_bound) {
            continue;
        }
        let msg = v.get("message").unwrap_or(&v);
        let Some(usage) = msg.get("usage") else {
            continue;
        };
        let inp = usage.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
        let cw = usage
            .get("cache_creation_input_tokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        let cr = usage
            .get("cache_read_input_tokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        let out = usage.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
        if let Some(m) = msg.get("model").and_then(|x| x.as_str()) {
            if !m.is_empty() && !m.starts_with('<') {
                last_model = Some(m.to_string());
            }
        }
        let key = msg
            .get("id")
            .and_then(|x| x.as_str())
            .map(String::from)
            .unwrap_or_else(|| {
                anon_idx += 1;
                format!("anon_{anon_idx}")
            });
        let entry = by_msg.entry(key).or_insert((0, 0, 0, 0));
        if out >= entry.3 {
            *entry = (inp, cw, cr, out);
        }
    }

    let (mut ti, mut tcw, mut tcr, mut to) = (0u64, 0u64, 0u64, 0u64);
    for (i, cw, cr, o) in by_msg.into_values() {
        ti += i;
        tcw += cw;
        tcr += cr;
        to += o;
    }
    Ok((ti, tcw, tcr, to, last_model))
}

// ---------- CODEX METRICS ----------

fn scan_codex_metrics(cutoff: DateTime<Utc>, active_cutoff: DateTime<Utc>) -> ProviderUsageMetric {
    let mut metric = ProviderUsageMetric {
        provider: "codex".into(),
        label: "Codex".into(),
        sessions_count: 0,
        active_now_count: 0,
        top_model: Some("Codex".into()),
        input_tokens: 0,
        cache_write_tokens: 0,
        cache_read_tokens: 0,
        output_tokens: 0,
        billable_tokens: 0,
        total_tokens: 0,
        tokens_saved: 0,
        work_orders_offloaded: 0,
        mcp_context_calls: 0,
        savings_pct: 0.0,
    };
    let Some(home) = dirs::home_dir() else {
        return metric;
    };
    let root = home.join(".codex").join("sessions");
    if !root.is_dir() {
        return metric;
    }

    let mut model_counts: HashMap<String, u64> = HashMap::new();
    for entry in WalkDir::new(&root).max_depth(5).into_iter().flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        let Some(mtime) = file_mtime_utc(path) else {
            continue;
        };
        if mtime < cutoff {
            continue;
        }
        let Ok((inp, cw, cr, out, top_m)) = parse_codex_file_usage(path, cutoff) else {
            continue;
        };
        if inp + cw + cr + out > 0 {
            metric.sessions_count += 1;
            if mtime >= active_cutoff {
                metric.active_now_count += 1;
            }
            metric.input_tokens += inp;
            metric.cache_write_tokens += cw;
            metric.cache_read_tokens += cr;
            metric.output_tokens += out;
            if let Some(m) = top_m {
                *model_counts.entry(m).or_default() += 1;
            }
        }
    }

    metric.billable_tokens = metric.input_tokens + metric.cache_write_tokens + metric.output_tokens;
    metric.total_tokens = metric.billable_tokens + metric.cache_read_tokens;
    if let Some((m, _)) = model_counts.into_iter().max_by_key(|(_, c)| *c) {
        metric.top_model = Some(m);
    }
    metric
}

fn parse_codex_file_usage(
    path: &Path,
    cutoff: DateTime<Utc>,
) -> Result<(u64, u64, u64, u64, Option<String>)> {
    let file = File::open(path)?;
    let reader = BufReader::with_capacity(64 * 1024, file);

    // H15-06: Accumulate reset-aware positive deltas across strictly bounded `[cutoff, now+60s]`
    // events so mid-session counter resets preserve prior usage and invalid/future timestamps are ignored!
    let upper_bound = Utc::now() + Duration::seconds(60);
    let mut prev_counters: Option<(u64, u64, u64, u64)> = None;
    let (mut acc_i, mut acc_cw, mut acc_cr, mut acc_o) = (0u64, 0u64, 0u64, 0u64);
    let mut model: Option<String> = None;

    for line in reader.lines().flatten() {
        if model.is_none() && line.contains("\"thread_settings\"") {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if let Some(m) = v.pointer("/payload/thread_settings/model").and_then(|x| x.as_str()) {
                    if !m.is_empty() && m != "codex-auto-review" {
                        model = Some(m.to_string());
                    }
                }
            }
        }
        if !line.contains("\"token_count\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(tot) = v.pointer("/payload/info/total_token_usage") else {
            continue;
        };
        let raw_in = tot.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
        let cr = tot
            .get("cached_input_tokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        let cw = tot
            .get("cache_write_input_tokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        let out = tot.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
        let fresh_in = raw_in.saturating_sub(cr);

        // H16-05: Reject missing, malformed, or future timestamps BEFORE touching `prev_counters`!
        let Some(ts) = parse_bounded_timestamp(v.get("timestamp").and_then(|x| x.as_str()), upper_bound) else {
            continue;
        };
        if ts >= cutoff {
            let (di, dcw, dcr, dout) = match prev_counters {
                Some((pi, pcw, pcr, po)) => {
                    let reset = fresh_in < pi || out < po;
                    if reset {
                        (fresh_in, cw, cr, out)
                    } else {
                        (
                            fresh_in.saturating_sub(pi),
                            cw.saturating_sub(pcw),
                            cr.saturating_sub(pcr),
                            out.saturating_sub(po),
                        )
                    }
                }
                None => (fresh_in, cw, cr, out),
            };
            acc_i = acc_i.saturating_add(di);
            acc_cw = acc_cw.saturating_add(dcw);
            acc_cr = acc_cr.saturating_add(dcr);
            acc_o = acc_o.saturating_add(dout);
        }
        prev_counters = Some((fresh_in, cw, cr, out));
    }

    Ok((acc_i, acc_cw, acc_cr, acc_o, model))
}

// ---------- GEMINI / ANTIGRAVITY METRICS ----------

fn scan_gemini_metrics(cutoff: DateTime<Utc>, active_cutoff: DateTime<Utc>) -> ProviderUsageMetric {
    let mut metric = ProviderUsageMetric {
        provider: "gemini".into(),
        label: "Gemini / Antigravity".into(),
        sessions_count: 0,
        active_now_count: 0,
        top_model: None,
        input_tokens: 0,
        cache_write_tokens: 0,
        cache_read_tokens: 0,
        output_tokens: 0,
        billable_tokens: 0,
        total_tokens: 0,
        tokens_saved: 0,
        work_orders_offloaded: 0,
        mcp_context_calls: 0,
        savings_pct: 0.0,
    };
    let Some(home) = dirs::home_dir() else {
        return metric;
    };
    let root = home.join(".gemini").join("antigravity").join("brain");
    if !root.is_dir() {
        return metric;
    }

    let mut model_counts: HashMap<String, u64> = HashMap::new();
    let Ok(rd) = std::fs::read_dir(&root) else {
        return metric;
    };
    for entry in rd.flatten() {
        let transcript = entry
            .path()
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        if !transcript.is_file() {
            continue;
        }
        let Some(mtime) = file_mtime_utc(&transcript) else {
            continue;
        };
        if mtime < cutoff {
            continue;
        }
        let Ok((inp, cr, out, top_m)) = parse_antigravity_file_usage(&transcript, cutoff) else {
            continue;
        };
        if inp + cr + out > 0 {
            metric.sessions_count += 1;
            if mtime >= active_cutoff {
                metric.active_now_count += 1;
            }
            metric.input_tokens += inp;
            metric.cache_read_tokens += cr;
            metric.output_tokens += out;
            if let Some(m) = top_m {
                *model_counts.entry(m).or_default() += 1;
            }
        }
    }

    metric.billable_tokens = metric.input_tokens + metric.output_tokens;
    metric.total_tokens = metric.billable_tokens + metric.cache_read_tokens;
    metric.top_model = model_counts
        .into_iter()
        .max_by_key(|(_, c)| *c)
        .map(|(m, _)| m);
    metric
}

fn parse_antigravity_file_usage(
    path: &Path,
    cutoff: DateTime<Utc>,
) -> Result<(u64, u64, u64, Option<String>)> {
    let file = File::open(path)?;
    let reader = BufReader::with_capacity(64 * 1024, file);
    let (mut ti, mut tcr, mut to) = (0u64, 0u64, 0u64);
    let mut last_model: Option<String> = None;

    let upper_bound = Utc::now() + Duration::seconds(60);
    for line in reader.lines().flatten() {
        if !line.contains("\"PLANNER_RESPONSE\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if !ts_strictly_in_window(v.get("created_at").and_then(|x| x.as_str()), cutoff, upper_bound) {
            continue;
        }
        ti += v.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
        tcr += v
            .get("cache_read_tokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        to += v.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
        if let Some(m) = v.get("model").and_then(|x| x.as_str()) {
            if !m.is_empty() {
                last_model = Some(m.to_string());
            }
        }
    }
    Ok((ti, tcr, to, last_model))
}

// ---------- LIVE SESSION DISCOVERY (HEAD + TAIL FAST SCANNER) ----------

pub fn discover_live_sessions(limit: usize) -> Vec<LiveSession> {
    let Some(home) = dirs::home_dir() else {
        return vec![];
    };
    let cutoff = Utc::now() - Duration::hours(72);
    let active_cutoff = Utc::now() - Duration::minutes(20);
    let mut candidates: Vec<(DateTime<Utc>, String, PathBuf)> = Vec::new();

    // 1. Claude Code sessions (top-level project JSONLs, incorporating active subagent mtime!)
    let claude_root = home.join(".claude").join("projects");
    if claude_root.is_dir() {
        for entry in WalkDir::new(&claude_root).max_depth(2).into_iter().flatten() {
            if entry.file_type().is_file()
                && entry.path().extension().and_then(|s| s.to_str()) == Some("jsonl")
            {
                if let Some(mt) = effective_claude_session_mtime(entry.path()) {
                    if mt >= cutoff {
                        candidates.push((mt, "claude".into(), entry.path().to_path_buf()));
                    }
                }
            }
        }
    }

    // 2. Codex sessions
    let codex_root = home.join(".codex").join("sessions");
    if codex_root.is_dir() {
        for entry in WalkDir::new(&codex_root).max_depth(5).into_iter().flatten() {
            if entry.file_type().is_file()
                && entry.path().extension().and_then(|s| s.to_str()) == Some("jsonl")
            {
                if let Some(mt) = file_mtime_utc(entry.path()) {
                    if mt >= cutoff {
                        candidates.push((mt, "codex".into(), entry.path().to_path_buf()));
                    }
                }
            }
        }
    }

    // 3. Antigravity / Gemini sessions
    let agy_root = home.join(".gemini").join("antigravity").join("brain");
    if agy_root.is_dir() {
        if let Ok(rd) = std::fs::read_dir(&agy_root) {
            for entry in rd.flatten() {
                let tr = entry
                    .path()
                    .join(".system_generated")
                    .join("logs")
                    .join("transcript.jsonl");
                if tr.is_file() {
                    if let Some(mt) = file_mtime_utc(&tr) {
                        if mt >= cutoff {
                            candidates.push((mt, "gemini".into(), tr));
                        }
                    }
                }
            }
        }
    }

    candidates.sort_by(|a, b| b.0.cmp(&a.0));

    let mut sessions = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();

    for (mt, prov, path) in candidates.into_iter().take(limit * 3) {
        if sessions.len() >= limit {
            break;
        }
        let parsed = match prov.as_str() {
            "claude" => inspect_claude_session(&path, mt, active_cutoff),
            "codex" => inspect_codex_session(&path, mt, active_cutoff),
            "gemini" => inspect_gemini_session(&path, mt, active_cutoff),
            _ => None,
        };
        if let Some(s) = parsed {
            if seen_ids.insert(s.id.clone()) {
                sessions.push(s);
            }
        }
    }
    sessions
}

/// Computes effective mtime of a Claude Code session JSONL by taking max(parent.jsonl,
/// <session_id>/subagents/*.jsonl) so sessions actively running subagents stay "working" in UI!
fn effective_claude_session_mtime(path: &Path) -> Option<DateTime<Utc>> {
    let mut best = file_mtime_utc(path)?;
    if let (Some(parent), Some(stem)) = (path.parent(), path.file_stem()) {
        let sub_dir = parent.join(stem).join("subagents");
        if let Ok(rd) = std::fs::read_dir(&sub_dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                    if let Some(smt) = file_mtime_utc(&p) {
                        if smt > best {
                            best = smt;
                        }
                    }
                }
            }
        }
    }
    Some(best)
}

/// M28-01: Full-file chunked backward scanner resolving the LATEST authoritative read-only mode
/// across arbitrarily long JSONL logs (zero middle-gap blind spot between head and tail windows!).
/// Stops immediately on the newest authoritative record:
/// - Codex (`is_codex = true`): newest `type == "turn_context"` -> `true` ONLY when
///   `payload.sandbox_policy.type == "read-only"` (missing/`null`/other policy immediately returns `false`).
/// - Claude (`is_codex = false`): newest record carrying key `"permissionMode"` -> `true` ONLY when
///   `"permissionMode" == "plan"` (`null`/non-string/other mode immediately returns `false`).
/// Conservatively returns `false` (writable) on I/O errors, oversized lines (>8 MiB), malformed JSON
/// newer than any authoritative record, or absence of any authoritative record.
fn resolve_latest_read_only_mode(path: &Path, is_codex: bool) -> bool {
    const CHUNK_SIZE: usize = 64 * 1024;
    const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(file_len) = file.metadata().map(|m| m.len()) else {
        return false;
    };
    if file_len == 0 {
        return false;
    }

    let inspect_line = |raw_line: &[u8]| -> Option<bool> {
        // M29-01: Enforce MAX_LINE_BYTES on EVERY completed raw record BEFORE trimming or parsing!
        if raw_line.len() > MAX_LINE_BYTES {
            return Some(false);
        }
        let mut line = raw_line;
        while matches!(line.last(), Some(b'\r' | b'\n' | b' ' | b'\t')) {
            line = &line[..line.len() - 1];
        }
        while matches!(line.first(), Some(b' ' | b'\t')) {
            line = &line[1..];
        }
        if line.is_empty() {
            return None;
        }
        let Ok(text) = std::str::from_utf8(line) else {
            return Some(false);
        };
        let Ok(v) = serde_json::from_str::<Value>(text) else {
            return Some(false);
        };
        if is_codex {
            if v.get("type").and_then(|x| x.as_str()) == Some("turn_context") {
                let is_ro = v
                    .pointer("/payload/sandbox_policy/type")
                    .and_then(|x| x.as_str())
                    .map(|s| s.trim().eq_ignore_ascii_case("read-only"))
                    .unwrap_or(false);
                return Some(is_ro);
            }
        } else if let Some(obj) = v.as_object() {
            if obj.contains_key("permissionMode") {
                let is_ro = obj
                    .get("permissionMode")
                    .and_then(|x| x.as_str())
                    .map(|s| s.trim().eq_ignore_ascii_case("plan"))
                    .unwrap_or(false);
                return Some(is_ro);
            }
        }
        None
    };

    // L29-01 + M29-01: Scan each newly read 64 KiB chunk ONCE in O(N) total time without ever
    // rescanning accumulated fragments; enforce MAX_LINE_BYTES on every completed & partial record!
    let mut pos = file_len;
    let mut rev_fragments: Vec<Vec<u8>> = Vec::new();
    let mut acc_len: usize = 0;

    let assemble_and_inspect = |prefix: &[u8],
                                rev_frags: &mut Vec<Vec<u8>>,
                                acc: &mut usize|
     -> Option<bool> {
        let total_len = prefix.len().saturating_add(*acc);
        if total_len > MAX_LINE_BYTES {
            rev_frags.clear();
            *acc = 0;
            return Some(false);
        }
        if rev_frags.is_empty() {
            return inspect_line(prefix);
        }
        let mut full = Vec::with_capacity(total_len);
        full.extend_from_slice(prefix);
        for frag in rev_frags.iter().rev() {
            full.extend_from_slice(frag);
        }
        rev_frags.clear();
        *acc = 0;
        inspect_line(&full)
    };

    while pos > 0 {
        let read_size = (pos as usize).min(CHUNK_SIZE);
        pos -= read_size as u64;
        if file.seek(SeekFrom::Start(pos)).is_err() {
            return false;
        }
        let mut chunk = vec![0u8; read_size];
        if file.read_exact(&mut chunk).is_err() {
            return false;
        }
        let mut end = chunk.len();
        let mut idx = end;
        while idx > 0 {
            idx -= 1;
            if chunk[idx] == b'\n' {
                if let Some(decision) =
                    assemble_and_inspect(&chunk[idx + 1..end], &mut rev_fragments, &mut acc_len)
                {
                    return decision;
                }
                end = idx;
            }
        }
        if pos == 0 {
            if let Some(decision) =
                assemble_and_inspect(&chunk[..end], &mut rev_fragments, &mut acc_len)
            {
                return decision;
            }
        } else if end > 0 {
            acc_len = acc_len.saturating_add(end);
            if acc_len > MAX_LINE_BYTES {
                return false;
            }
            rev_fragments.push(chunk[..end].to_vec());
        }
    }
    false
}

fn inspect_claude_session(
    path: &Path,
    mtime: DateTime<Utc>,
    active_cutoff: DateTime<Utc>,
) -> Option<LiveSession> {
    let session_id = path.file_stem()?.to_str()?.to_string();
    let head = read_head_lines(path, 32 * 1024);
    let tail = read_tail_lines(path, 160 * 1024);

    let mut repo_path: Option<String> = None;
    let mut first_user = String::new();
    let mut recent_user = String::new();
    let mut last_summary = String::new();
    let mut model: Option<String> = None;
    let mut tail_in = 0u64;
    let mut tail_out = 0u64;
    let mut tail_cache = 0u64;

    for line in &head {
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            if repo_path.is_none() {
                repo_path = v.get("cwd").and_then(|x| x.as_str()).map(String::from);
            }
            if first_user.is_empty() && v.get("type").and_then(|x| x.as_str()) == Some("user") {
                if let Some(t) = extract_claude_text(v.pointer("/message/content")) {
                    if !t.starts_with("<system-reminder") && !t.starts_with("<local-command") && t.len() > 8 {
                        first_user = compact_snippet(&t, 120);
                    }
                }
            }
        }
    }

    for line in tail.iter().rev() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if repo_path.is_none() {
            repo_path = v.get("cwd").and_then(|x| x.as_str()).map(String::from);
        }
        let kind = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        if kind == "assistant" {
            if model.is_none() {
                model = v.pointer("/message/model").and_then(|x| x.as_str()).map(String::from);
            }
            if last_summary.is_empty() {
                if let Some(t) = extract_claude_text(v.pointer("/message/content")) {
                    if t.len() > 10 {
                        last_summary = compact_snippet(&t, 240);
                    }
                }
            }
            if let Some(u) = v.pointer("/message/usage") {
                tail_in += u.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0)
                    + u.get("cache_creation_input_tokens")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0);
                tail_out += u.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                tail_cache += u
                    .get("cache_read_input_tokens")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
            }
        } else if kind == "user" && recent_user.is_empty() {
            if let Some(t) = extract_claude_text(v.pointer("/message/content")) {
                if !t.starts_with("<system-reminder") && !t.starts_with("<local-command") && t.len() > 6 {
                    recent_user = compact_snippet(&t, 180);
                }
            }
        }
    }

    let git = repo_path.as_deref().map(Path::new).map(inspect_git_snapshot);
    // H17-05: Normalize checkout identity to the discovered Git toplevel so two sessions inside
    // sibling subdirectories (`repo/web` vs `repo/src`) group into one checkout in collision radar.
    let effective_repo_path = git
        .as_ref()
        .and_then(|g| g.git_root.clone())
        .or(repo_path);
    let project = infer_project_name(
        effective_repo_path.as_deref(),
        path.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str()),
    );
    let title = if !first_user.is_empty() {
        first_user.clone()
    } else if !recent_user.is_empty() {
        recent_user.clone()
    } else {
        format!("Sessão Claude ({project})")
    };

    let is_read_only = resolve_latest_read_only_mode(path, false);

    Some(LiveSession {
        id: format!("claude:{session_id}"),
        provider: "claude".into(),
        session_id,
        source_path: path.to_string_lossy().to_string(),
        project,
        repo_path: effective_repo_path,
        is_worktree: git.as_ref().map(|g| g.is_worktree).unwrap_or(false),
        git_branch: git.as_ref().and_then(|g| g.branch.clone()),
        git_head: git.as_ref().and_then(|g| g.head.clone()),
        dirty_files_count: git.as_ref().map(|g| g.dirty_files.len()).unwrap_or(0),
        dirty_files_preview: git
            .as_ref()
            .map(|g| g.dirty_files.iter().take(8).cloned().collect())
            .unwrap_or_default(),
        dirty_files_all: git
            .as_ref()
            .map(|g| g.dirty_files.iter().take(512).cloned().collect())
            .unwrap_or_default(),
        git_discovery_error: git.as_ref().and_then(|g| g.dirty_discovery_error.clone()),
        title,
        recent_user_goal: if recent_user.is_empty() { first_user } else { recent_user },
        last_summary,
        model,
        billable_tokens: tail_in + tail_out,
        output_tokens: tail_out,
        cache_tokens: tail_cache,
        last_active_at: mtime.to_rfc3339(),
        is_active_now: mtime >= active_cutoff,
        is_read_only,
    })
}

fn inspect_codex_session(
    path: &Path,
    mtime: DateTime<Utc>,
    active_cutoff: DateTime<Utc>,
) -> Option<LiveSession> {
    let head = read_head_lines(path, 32 * 1024);
    let tail = read_tail_lines(path, 160 * 1024);

    let mut session_id = path.file_stem()?.to_str()?.to_string();
    let mut repo_path: Option<String> = None;
    let mut model: Option<String> = None;
    let mut is_auto_review = false;
    let mut first_user = String::new();
    let mut recent_user = String::new();
    let mut last_summary = String::new();
    let mut billable = 0u64;
    let mut out_tok = 0u64;
    let mut cache_tok = 0u64;

    for line in &head {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let t = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        if t == "session_meta" {
            if let Some(sid) = v.pointer("/payload/session_id").and_then(|x| x.as_str()) {
                session_id = sid.to_string();
            }
            if let Some(cwd) = v.pointer("/payload/cwd").and_then(|x| x.as_str()) {
                repo_path = Some(cwd.to_string());
            }
        }
        if t == "turn_context" && repo_path.is_none() {
            if let Some(cwd) = v.pointer("/payload/cwd").and_then(|x| x.as_str()) {
                repo_path = Some(cwd.to_string());
            }
        }
        if t == "event_msg"
            && v.pointer("/payload/type").and_then(|x| x.as_str()) == Some("thread_settings_applied")
        {
            if let Some(m) = v.pointer("/payload/thread_settings/model").and_then(|x| x.as_str()) {
                if m == "codex-auto-review" {
                    is_auto_review = true;
                } else {
                    model = Some(m.to_string());
                }
            }
        }
        if first_user.is_empty() && t == "event_msg" {
            if v.pointer("/payload/type").and_then(|x| x.as_str()) == Some("user_message") {
                if let Some(msg) = v.pointer("/payload/message").and_then(|x| x.as_str()) {
                    first_user = compact_snippet(msg, 120);
                }
            }
        }
    }

    // Skip internal guardian auto-review sub-rollouts so the user sees only real sessions
    if is_auto_review {
        return None;
    }

    for line in tail.iter().rev() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("type").and_then(|x| x.as_str()) != Some("event_msg") {
            continue;
        }
        let ptype = v.pointer("/payload/type").and_then(|x| x.as_str()).unwrap_or("");
        match ptype {
            "task_complete" if last_summary.is_empty() => {
                if let Some(msg) = v.pointer("/payload/last_agent_message").and_then(|x| x.as_str()) {
                    last_summary = compact_snippet(msg, 240);
                }
            }
            "item_completed" if last_summary.is_empty() => {
                if v.pointer("/payload/item/type").and_then(|x| x.as_str()) == Some("AgentMessage") {
                    if let Some(arr) = v.pointer("/payload/item/content").and_then(|x| x.as_array()) {
                        let txt: String = arr
                            .iter()
                            .filter_map(|c| c.get("text").and_then(|x| x.as_str()))
                            .collect::<Vec<_>>()
                            .join(" ");
                        if !txt.trim().is_empty() {
                            last_summary = compact_snippet(&txt, 240);
                        }
                    }
                }
            }
            "user_message" if recent_user.is_empty() => {
                if let Some(msg) = v.pointer("/payload/message").and_then(|x| x.as_str()) {
                    recent_user = compact_snippet(msg, 180);
                }
            }
            "token_count" if billable == 0 => {
                if let Some(tot) = v.pointer("/payload/info/total_token_usage") {
                    let raw_in = tot.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                    cache_tok = tot
                        .get("cached_input_tokens")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0);
                    out_tok = tot.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                    billable = raw_in.saturating_sub(cache_tok) + out_tok;
                }
            }
            _ => {}
        }
    }

    let git = repo_path.as_deref().map(Path::new).map(inspect_git_snapshot);
    let effective_repo_path = git
        .as_ref()
        .and_then(|g| g.git_root.clone())
        .or(repo_path);
    let project = infer_project_name(effective_repo_path.as_deref(), None);
    let raw_title = if !first_user.is_empty() {
        first_user.clone()
    } else if !recent_user.is_empty() {
        recent_user.clone()
    } else if !last_summary.is_empty() {
        compact_snippet(&last_summary, 90)
    } else {
        String::new()
    };
    let rt_lower = raw_title.trim().to_ascii_lowercase();
    let title = if rt_lower.is_empty() {
        format!("Sessão Codex ({project})")
    } else if rt_lower.starts_with('<')
        || rt_lower.contains("<heartbeat")
        || rt_lower.contains("<automation_id")
    {
        format!("Automação Codex ({project})")
    } else if rt_lower.starts_with('{')
        && (rt_lower.contains("\"risk_level\"")
            || rt_lower.contains("\"user_authorization\"")
            || rt_lower.contains("\"outcome\""))
    {
        format!("Sessão Codex ({project})")
    } else {
        raw_title
    };

    let is_read_only = resolve_latest_read_only_mode(path, true);

    Some(LiveSession {
        id: format!("codex:{session_id}"),
        provider: "codex".into(),
        session_id,
        source_path: path.to_string_lossy().to_string(),
        project,
        repo_path: effective_repo_path,
        is_worktree: git.as_ref().map(|g| g.is_worktree).unwrap_or(false),
        git_branch: git.as_ref().and_then(|g| g.branch.clone()),
        git_head: git.as_ref().and_then(|g| g.head.clone()),
        dirty_files_count: git.as_ref().map(|g| g.dirty_files.len()).unwrap_or(0),
        dirty_files_preview: git
            .as_ref()
            .map(|g| g.dirty_files.iter().take(8).cloned().collect())
            .unwrap_or_default(),
        dirty_files_all: git
            .as_ref()
            .map(|g| g.dirty_files.iter().take(512).cloned().collect())
            .unwrap_or_default(),
        git_discovery_error: git.as_ref().and_then(|g| g.dirty_discovery_error.clone()),
        title,
        recent_user_goal: if recent_user.is_empty() { first_user } else { recent_user },
        last_summary,
        model: model.or_else(|| Some("Codex".into())),
        billable_tokens: billable,
        output_tokens: out_tok,
        cache_tokens: cache_tok,
        last_active_at: mtime.to_rfc3339(),
        is_active_now: mtime >= active_cutoff,
        is_read_only,
    })
}

fn inspect_gemini_session(
    path: &Path,
    mtime: DateTime<Utc>,
    active_cutoff: DateTime<Utc>,
) -> Option<LiveSession> {
    // Path: ~/.gemini/antigravity/brain/<conv-id>/.system_generated/logs/transcript.jsonl
    let conv_id = path
        .parent()?
        .parent()?
        .parent()?
        .file_name()?
        .to_str()?
        .to_string();
    let head = read_head_lines(path, 32 * 1024);
    let tail = read_tail_lines(path, 160 * 1024);

    let mut first_user = String::new();
    let mut recent_user = String::new();
    let mut last_summary = String::new();
    let mut model: Option<String> = None;
    let mut repo_path: Option<String> = None;
    let mut billable = 0u64;
    let mut out_tok = 0u64;
    let mut cache_tok = 0u64;

    for line in &head {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if first_user.is_empty() && v.get("type").and_then(|x| x.as_str()) == Some("USER_INPUT") {
            if let Some(c) = v.get("content").and_then(|x| x.as_str()) {
                let cleaned = extract_user_request_tag(c);
                first_user = compact_snippet(&cleaned, 120);
            }
        }
        if repo_path.is_none() {
            repo_path = infer_repo_from_text(line);
        }
    }

    for line in tail.iter().rev() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if repo_path.is_none() {
            repo_path = infer_repo_from_text(line);
        }
        let kind = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        if kind == "PLANNER_RESPONSE" {
            if model.is_none() {
                model = v.get("model").and_then(|x| x.as_str()).map(String::from);
            }
            if last_summary.is_empty() {
                if let Some(r) = v.get("response").and_then(|x| x.as_str()) {
                    if r.trim().len() > 10 {
                        last_summary = compact_snippet(r, 240);
                    }
                } else if let Some(th) = v.get("thinking").and_then(|x| x.as_str()) {
                    if th.trim().len() > 10 {
                        last_summary = compact_snippet(th, 220);
                    }
                }
            }
            let inp = v.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
            let cr = v
                .get("cache_read_tokens")
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            let out = v.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
            billable += inp + out;
            out_tok += out;
            cache_tok += cr;
        } else if kind == "USER_INPUT" && recent_user.is_empty() {
            if let Some(c) = v.get("content").and_then(|x| x.as_str()) {
                let cleaned = extract_user_request_tag(c);
                recent_user = compact_snippet(&cleaned, 180);
            }
        }
    }

    if first_user.is_empty() && last_summary.is_empty() {
        return None;
    }

    let git = repo_path.as_deref().map(Path::new).map(inspect_git_snapshot);
    let effective_repo_path = git
        .as_ref()
        .and_then(|g| g.git_root.clone())
        .or(repo_path);
    let project = infer_project_name(effective_repo_path.as_deref(), None);
    let title = if !first_user.is_empty() {
        first_user.clone()
    } else {
        format!("Sessão Antigravity ({project})")
    };

    Some(LiveSession {
        id: format!("gemini:{conv_id}"),
        provider: "gemini".into(),
        session_id: conv_id,
        source_path: path.to_string_lossy().to_string(),
        project,
        repo_path: effective_repo_path,
        is_worktree: git.as_ref().map(|g| g.is_worktree).unwrap_or(false),
        git_branch: git.as_ref().and_then(|g| g.branch.clone()),
        git_head: git.as_ref().and_then(|g| g.head.clone()),
        dirty_files_count: git.as_ref().map(|g| g.dirty_files.len()).unwrap_or(0),
        dirty_files_preview: git
            .as_ref()
            .map(|g| g.dirty_files.iter().take(8).cloned().collect())
            .unwrap_or_default(),
        dirty_files_all: git
            .as_ref()
            .map(|g| g.dirty_files.iter().take(512).cloned().collect())
            .unwrap_or_default(),
        git_discovery_error: git.as_ref().and_then(|g| g.dirty_discovery_error.clone()),
        title,
        recent_user_goal: if recent_user.is_empty() { first_user } else { recent_user },
        last_summary,
        model,
        billable_tokens: billable,
        output_tokens: out_tok,
        cache_tokens: cache_tok,
        last_active_at: mtime.to_rfc3339(),
        is_active_now: mtime >= active_cutoff,
        is_read_only: false,
    })
}

// ---------- SEAMLESS SESSION HANDOFF PACKAGER ("PASSAGEM DE BASTÃO") ----------

/// R2-P1-04 + R3-P2-02 + R4: Dry-run handoff builder sharing the EXACT same Git/session assembly
/// logic as `capture_session_handoff` without committing WIP or writing to SQLite, also returning
/// full uncapped dirty file count and failing closed when the target repository directory is missing.
pub fn preview_session_handoff_with_counts(
    req: CaptureHandoffReq,
) -> Result<(NewSessionHandoff, usize)> {
    build_handoff_draft(req, false)
}

fn build_handoff_draft(
    req: CaptureHandoffReq,
    allow_wip_commit: bool,
) -> Result<(NewSessionHandoff, usize)> {
    let discovered = req.live_session_id.as_deref().and_then(|want| {
        discover_live_sessions(30)
            .into_iter()
            .find(|s| s.id == want || s.session_id == want)
    });

    let source_provider = req
        .source_provider
        .filter(|s| !s.trim().is_empty())
        .or_else(|| discovered.as_ref().map(|s| s.provider.clone()))
        .unwrap_or_else(|| "frontier".into());

    let source_session_id = req
        .source_session_id
        .filter(|s| !s.trim().is_empty())
        .or_else(|| discovered.as_ref().map(|s| s.session_id.clone()));

    let target_provider = req
        .target_provider
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "any".into());

    let explicit_repo = req
        .repo_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let repo_path = explicit_repo
        .clone()
        .or_else(|| discovered.as_ref().and_then(|s| s.repo_path.clone()))
        .unwrap_or_else(|| ".".into());

    // R3-P2-02 + R4: Never fabricate a clean-tree preview/capture for a missing or non-directory repo_path!
    if !Path::new(&repo_path).is_dir() {
        anyhow::bail!("Repository directory not found: {repo_path}");
    }

    let mut git = Some(inspect_git_snapshot(Path::new(&repo_path)));

    // Optional safe WIP commit ONLY when explicitly requested AND not a dry-run preview
    let mut wip_note = String::new();
    if allow_wip_commit && req.auto_wip_commit {
        if let Some(ref g) = git {
            if !g.dirty_files.is_empty() {
                if let Some(ref root) = g.git_root {
                    let add_ok = Command::new("git")
                        .arg("-C")
                        .arg(root)
                        .args(["add", "-A"])
                        .output()
                        .map(|o| o.status.success())
                        .unwrap_or(false);
                    if add_ok {
                        let msg = format!(
                            "wip(equinox): passagem de bastão de {source_provider} para {target_provider}"
                        );
                        let commit_out = Command::new("git")
                            .arg("-C")
                            .arg(root)
                            .args(["commit", "--no-verify", "-m", &msg])
                            .output();
                        if let Ok(o) = commit_out {
                            if o.status.success() {
                                wip_note = "Commit WIP salvo automaticamente antes da passagem.".into();
                                git = Some(inspect_git_snapshot(Path::new(&repo_path)));
                            }
                        }
                    }
                }
            }
        }
    }

    let project = req
        .project
        .filter(|s| !s.trim().is_empty())
        .or_else(|| discovered.as_ref().map(|s| s.project.clone()))
        .unwrap_or_else(|| infer_project_name(Some(&repo_path), None));

    let title = req
        .title
        .filter(|s| !s.trim().is_empty())
        .or_else(|| discovered.as_ref().map(|s| s.title.clone()))
        .unwrap_or_else(|| format!("Passagem de bastão: {project}"));

    let objective = req
        .objective
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            discovered.as_ref().map(|s| {
                if !s.recent_user_goal.is_empty() {
                    s.recent_user_goal.clone()
                } else {
                    s.title.clone()
                }
            })
        })
        .unwrap_or_else(|| title.clone());

    let mut completed = req
        .completed_summary
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            discovered
                .as_ref()
                .map(|s| s.last_summary.clone())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "Sessão anterior capturada automaticamente pelo Equinox.".into());
    if !wip_note.is_empty() {
        completed.push_str(&format!("\n{wip_note}"));
    }
    if let Some(ref g) = git {
        if !g.recent_commits.is_empty() {
            completed.push_str(&format!(
                "\nCommits recentes:\n- {}",
                g.recent_commits.join("\n- ")
            ));
        }
    }

    let pending_next_steps = req
        .pending_next_steps
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            if let Some(ref g) = git {
                if let Some(ref gerr) = g.dirty_discovery_error {
                    format!(
                        "Estado Git indisponível ({}) — execute `git status` no repositório antes de continuar para confirmar alterações pendentes.",
                        compact_snippet(gerr, 80)
                    )
                } else if !g.dirty_files.is_empty() {
                    format!(
                        "Revisar os {} arquivos modificados na árvore de trabalho, continuar o objetivo acima sem refazer trabalho já pronto e rodar os testes.",
                        g.dirty_files.len()
                    )
                } else {
                    "Continuar o objetivo acima a partir do último commit sem refazer trabalho já concluído.".into()
                }
            } else {
                "Continuar o objetivo acima exatamente de onde a sessão anterior parou.".into()
            }
        });

    let mut touched_files = req.touched_files;
    if touched_files.is_empty() {
        if let Some(ref g) = git {
            touched_files = g.dirty_files.iter().take(25).cloned().collect();
        }
    }

    let worktree_path = git.as_ref().and_then(|g| {
        if g.is_worktree {
            g.git_root.clone()
        } else {
            None
        }
    });
    let git_branch = git.as_ref().and_then(|g| g.branch.clone());
    let git_head = git.as_ref().and_then(|g| g.head.clone());
    let git_diff_stat = git.as_ref().and_then(|g| g.diff_stat.clone());

    // Build self-contained markdown resumption prompt (works with or without MCP!)
    let files_md = if touched_files.is_empty() {
        if let Some(gerr) = git.as_ref().and_then(|g| g.dirty_discovery_error.as_deref()) {
            format!(
                "(estado Git indisponível: {} — execute `git status` para verificar alterações locais)",
                compact_snippet(gerr, 100)
            )
        } else {
            "(nenhum arquivo sujo — trabalho limpo no HEAD)".to_string()
        }
    } else {
        touched_files
            .iter()
            .take(20)
            .map(|f| format!("- `{f}`"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let resume_prompt = format!(
        "# Passagem de Bastão Equinox ({source_provider} → {target_provider})\n\
         - **Projeto:** `{project}`\n\
         - **Repositório / Worktree:** `{}`\n\
         - **Branch / HEAD:** `{}` @ `{}`\n\n\
         ## Objetivo em andamento\n{}\n\n\
         ## O que já foi feito (não repetir)\n{}\n\n\
         ## Arquivos modificados / em foco\n{}\n\n\
         ## Próximo passo imediato\n{}\n\n\
         > Se você tem MCP Equinox conectado, delegue testes e fatias granulares pro PC local com `equinox_offload_task` (omita `use_worktree` para modo automático) e feche com `equinox_memory_save(kind=\"handoff\")`.",
        worktree_path.as_deref().unwrap_or(&repo_path),
        git_branch.as_deref().unwrap_or("desconhecida"),
        git_head.as_deref().unwrap_or("n/a"),
        objective,
        completed,
        files_md,
        pending_next_steps
    );

    let total_dirty_files = git.as_ref().map(|g| g.dirty_files.len()).unwrap_or(touched_files.len());
    Ok((
        NewSessionHandoff {
            source_provider,
            source_session_id,
            target_provider,
            project,
            repo_path,
            worktree_path,
            git_branch,
            git_head,
            title,
            objective,
            completed_summary: completed,
            pending_next_steps,
            touched_files,
            git_diff_stat,
            resume_prompt,
        },
        total_dirty_files,
    ))
}

pub fn capture_session_handoff(
    db: &Db,
    tx: &broadcast::Sender<String>,
    req: CaptureHandoffReq,
) -> Result<SessionHandoff> {
    let (draft, _) = build_handoff_draft(req, true)?;
    let source_provider = draft.source_provider.clone();
    let target_provider = draft.target_provider.clone();
    let project = draft.project.clone();
    let repo_path = draft.repo_path.clone();
    let git_branch = draft.git_branch.clone();
    let git_head = draft.git_head.clone();
    let title = draft.title.clone();
    let pending_next_steps = draft.pending_next_steps.clone();
    let saved = db.insert_session_handoff(draft)?;

    // R3-P1-03: Mirror handoff into Shared Brain WITH canonical `repo_key` so same-basename
    // checkouts (e.g. two `Alpha` checkouts) NEVER leak handoff notes across checkouts!
    let _ = db.insert_memory_with_repo_key(
        NewMemory {
            kind: "handoff".into(),
            scope: project.clone(),
            title: format!("Bastão {} ({} → {}): {}", saved.id, source_provider, target_provider, title),
            content: format!(
                "Branch: {} @ {}. Repo: {}. Próximo passo: {}. Use equinox_resume_handoff(handoff_id=\"{}\") para retomar sem perda de contexto.",
                git_branch.as_deref().unwrap_or("n/a"),
                git_head.as_deref().unwrap_or("n/a"),
                repo_path,
                compact_snippet(&pending_next_steps, 180),
                saved.id
            ),
            source_provider: source_provider.clone(),
            tags: vec!["session-handoff".into(), saved.id.clone(), target_provider.clone()],
            pinned: true,
        },
        Some(&repo_path),
    );

    let _ = db.log_event(
        "handoff",
        &source_provider,
        &format!("Passagem de bastão criada ({source_provider} → {target_provider}): {title}"),
        &format!("{} · branch {} · {}", saved.id, git_branch.as_deref().unwrap_or("-"), project),
        0,
        2500,
    );
    let _ = tx.send(json!({"type": "handoff_updated", "data": {"id": saved.id, "status": "ready"}}).to_string());
    invalidate_metrics_cache();

    Ok(saved)
}

pub fn resume_handoff_markdown(
    db: &Db,
    tx: &broadcast::Sender<String>,
    handoff_id: Option<&str>,
    project: Option<&str>,
    caller: &str,
) -> Result<(SessionHandoff, String)> {
    let target = if let Some(id) = handoff_id.filter(|s| !s.trim().is_empty()) {
        db.get_session_handoff(id)?
            .ok_or_else(|| anyhow!("Handoff `{id}` não encontrado."))?
    } else {
        db.list_session_handoffs(project, Some("ready"), 1)?
            .into_iter()
            .next()
            .ok_or_else(|| {
                anyhow!(
                    "Nenhum handoff pendente encontrado para escopo `{}`.",
                    project.unwrap_or("global")
                )
            })?
    };

    let claimed = db
        .claim_session_handoff(&target.id, caller)?
        .unwrap_or(target);

    let _ = db.log_event(
        "handoff",
        caller,
        &format!("Bastão retomado por {caller}: {}", claimed.title),
        &format!("{} ({} → {})", claimed.id, claimed.source_provider, caller),
        0,
        4000,
    );
    let _ = tx.send(
        json!({"type": "handoff_updated", "data": {"id": claimed.id, "status": "claimed", "claimed_by": caller}})
            .to_string(),
    );

    let parallel = build_parallel_awareness_markdown(db, &claimed.project, caller);
    let mut md = format!(
        "## Bastão `{}` assumido por `{caller}`\n\n{}",
        claimed.id, claimed.resume_prompt
    );
    if let Some(ref stat) = claimed.git_diff_stat {
        if !stat.trim().is_empty() {
            md.push_str(&format!("\n\n### Git diff --stat no momento do bastão\n```\n{}\n```", stat));
        }
    }
    if !parallel.is_empty() {
        md.push_str(&parallel);
    }
    Ok((claimed, md))
}

/// Builds a compact live parallel-session & pending-handoff section injected into `equinox_get_context`
/// so sibling Claude/Codex/Gemini sessions never duplicate work or collide on the same files.
pub fn build_parallel_awareness_markdown(db: &Db, scope: &str, caller: &str) -> String {
    let mut out = String::new();
    let scope_filter = if scope.trim().is_empty() || scope == "global" {
        None
    } else {
        Some(scope)
    };

    if let Ok(ready) = db.list_session_handoffs(scope_filter, Some("ready"), 3) {
        if !ready.is_empty() {
            out.push_str("\n\n## Pending Session Handoffs (Ready to Resume)\n");
            for h in ready {
                out.push_str(&format!(
                    "- **{}** (`{} → {}` | `{}` @ `{}`): {} — Call `equinox_resume_handoff(handoff_id=\"{}\")` to pick up seamlessly.\n",
                    h.id,
                    h.source_provider,
                    h.target_provider,
                    h.git_branch.as_deref().unwrap_or("-"),
                    h.git_head.as_deref().unwrap_or("-"),
                    compact_snippet(&h.title, 90),
                    h.id
                ));
            }
        }
    }

    let live: Vec<LiveSession> = discover_live_sessions(12)
        .into_iter()
        .filter(|s| {
            s.is_active_now
                && (scope_filter.is_none()
                    || s.project.eq_ignore_ascii_case(scope)
                    || s.repo_path
                        .as_deref()
                        .map(|r| r.to_ascii_lowercase().contains(&scope.to_ascii_lowercase()))
                        .unwrap_or(false))
        })
        .take(4)
        .collect();

    if !live.is_empty() {
        out.push_str(&format!(
            "\n## Active Parallel Sessions on `{}` (Avoid File Collisions)\n",
            scope
        ));
        for s in live {
            let files_str = if let Some(ref gerr) = s.git_discovery_error {
                format!("git status unavailable ({})", compact_snippet(gerr, 60))
            } else if s.dirty_files_preview.is_empty() {
                "clean tree".to_string()
            } else {
                format!(
                    "{} dirty ({})",
                    s.dirty_files_count,
                    s.dirty_files_preview
                        .iter()
                        .take(4)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            let self_tag = if s.provider == caller { " (same provider)" } else { "" };
            out.push_str(&format!(
                "- **[{}]{self_tag}** branch `{}` · {} · `{}`\n",
                s.provider,
                s.git_branch.as_deref().unwrap_or("-"),
                files_str,
                compact_snippet(&s.title, 80)
            ));
        }
    }

    out
}

// ---------- GIT & IO HELPERS ----------

pub fn inspect_git_snapshot(dir: &Path) -> GitSnapshot {
    // M20-03: Distinguish a confirmed non-Git directory from operational Git root discovery failure
    // so broken checkouts propagate `dirty_discovery_error` into `LiveSession` instead of looking clean!
    let toplevel = match Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
    {
        Ok(out) if out.status.success() => match String::from_utf8(out.stdout) {
            Ok(raw) => {
                let trimmed = raw.trim_end_matches(['\r', '\n']).to_string();
                if trimmed.is_empty() {
                    Err("git rev-parse --show-toplevel returned empty output".to_string())
                } else {
                    Ok(Some(trimmed))
                }
            }
            Err(e) => Err(format!("Non-UTF-8 git toplevel path: {e}")),
        },
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let low = stderr.to_ascii_lowercase();
            let has_git_ancestor = std::env::var_os("GIT_DIR").is_some()
                || std::fs::canonicalize(dir)
                    .map(|c| {
                        c.ancestors()
                            .any(|a| a.join(".git").try_exists().unwrap_or(true))
                    })
                    .unwrap_or(true);
            if out.status.code() == Some(128)
                && low.contains("not a git repository")
                && !has_git_ancestor
            {
                Ok(None)
            } else {
                Err(format!(
                    "git rev-parse --show-toplevel failed (exit {:?}): {}",
                    out.status.code(),
                    stderr.trim()
                ))
            }
        }
        Err(e) => Err(format!("Failed executing git rev-parse: {e}")),
    };
    let root = match toplevel {
        Ok(Some(r)) => r,
        Ok(None) => {
            return GitSnapshot {
                git_root: None,
                is_worktree: false,
                branch: None,
                head: None,
                recent_commits: vec![],
                dirty_files: vec![],
                dirty_discovery_error: None,
                diff_stat: None,
            };
        }
        Err(err_msg) => {
            tracing::warn!(repo = %dir.display(), "Git root discovery failed in telemetry snapshot: {err_msg}");
            return GitSnapshot {
                git_root: None,
                is_worktree: false,
                branch: None,
                head: None,
                recent_commits: vec![],
                dirty_files: vec![],
                dirty_discovery_error: Some(err_msg),
                diff_stat: None,
            };
        }
    };
    let root_path = Path::new(&root);
    let is_worktree = root_path.join(".git").is_file();
    let branch = run_git(root_path, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let head = run_git(root_path, &["rev-parse", "--short", "HEAD"]);
    let recent_commits = run_git(root_path, &["log", "-n", "4", "--oneline"])
        .map(|s| s.lines().map(String::from).collect())
        .unwrap_or_default();
    // H17-05 + M19-01: Parse NUL-delimited `git status --porcelain=v1 -z -uall` preserving full dirty count
    // and surfacing any discovery/UTF-8 error explicitly instead of silently presenting as clean.
    let (dirty_files, dirty_discovery_error) = match crate::config::collect_git_dirty_paths_z_all(root_path) {
        Ok(files) => (files, None),
        Err(e) => {
            tracing::warn!(
                repo = %root_path.display(),
                "Git dirty-file discovery failed in telemetry snapshot: {e}"
            );
            (vec![], Some(e.to_string()))
        }
    };
    let diff_stat = run_git(root_path, &["diff", "--stat"]).filter(|s| !s.trim().is_empty());

    GitSnapshot {
        git_root: Some(root),
        is_worktree,
        branch,
        head,
        recent_commits,
        dirty_files,
        dirty_discovery_error,
        diff_stat,
    }
}

fn run_git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn file_mtime_utc(path: &Path) -> Option<DateTime<Utc>> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    Some(DateTime::<Utc>::from(modified))
}

fn read_head_lines(path: &Path, max_bytes: usize) -> Vec<String> {
    let Ok(mut f) = File::open(path) else {
        return vec![];
    };
    let mut buf = vec![0u8; max_bytes];
    let Ok(n) = f.read(&mut buf) else {
        return vec![];
    };
    buf.truncate(n);
    String::from_utf8_lossy(&buf)
        .lines()
        .map(String::from)
        .collect()
}

fn read_tail_lines(path: &Path, max_bytes: u64) -> Vec<String> {
    let Ok(mut f) = File::open(path) else {
        return vec![];
    };
    let Ok(meta) = f.metadata() else {
        return vec![];
    };
    let len = meta.len();
    let skip_first_partial = len > max_bytes;
    if skip_first_partial {
        let _ = f.seek(SeekFrom::End(-(max_bytes as i64)));
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return vec![];
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<String> = text.lines().map(String::from).collect();
    if skip_first_partial && !lines.is_empty() {
        lines.remove(0);
    }
    lines
}

fn extract_claude_text(content: Option<&Value>) -> Option<String> {
    let val = content?;
    if let Some(s) = val.as_str() {
        return Some(s.to_string());
    }
    if let Some(arr) = val.as_array() {
        let parts: Vec<&str> = arr
            .iter()
            .filter_map(|item| {
                if item.get("type").and_then(|x| x.as_str()) == Some("text") {
                    item.get("text").and_then(|x| x.as_str())
                } else {
                    None
                }
            })
            .collect();
        if !parts.is_empty() {
            return Some(parts.join(" "));
        }
    }
    None
}

fn extract_user_request_tag(raw: &str) -> String {
    if let Some(s) = raw.find("<USER_REQUEST>") {
        let after = &raw[s + "<USER_REQUEST>".len()..];
        if let Some(e) = after.find("</USER_REQUEST>") {
            return after[..e].trim().to_string();
        }
        return after.trim().to_string();
    }
    raw.trim().to_string()
}

fn infer_repo_from_text(line: &str) -> Option<String> {
    // Look for Windows paths like D:\\Dev\\...\\Repo or C:\\Users\\...\\worktrees\\...\\Repo
    for needle in ["D:\\\\Dev\\\\", "D:/Dev/", "C:\\\\Users\\\\"] {
        if let Some(idx) = line.find(needle) {
            let slice = &line[idx..];
            let end = slice
                .find(|c: char| matches!(c, '"' | '\'' | '\n' | '\r' | ' ' | ',' | '}'))
                .unwrap_or(slice.len());
            let raw = slice[..end].replace("\\\\", "\\");
            let p = Path::new(&raw);
            // Walk up to find existing git repo dir (skip .gemini/.system_generated logs)
            if raw.contains(".gemini\\antigravity") {
                continue;
            }
            let mut cur = if p.is_file() { p.parent() } else { Some(p) };
            for _ in 0..8 {
                if let Some(d) = cur {
                    if d.join(".git").exists() {
                        return Some(d.to_string_lossy().to_string());
                    }
                    cur = d.parent();
                } else {
                    break;
                }
            }
        }
    }
    None
}

fn infer_project_name(repo_path: Option<&str>, fallback_slug: Option<&str>) -> String {
    if let Some(rp) = repo_path {
        let label = crate::config::human_project_name("", Some(rp));
        if label != "Sessões gerais" {
            return label;
        }
    }
    if let Some(slug) = fallback_slug {
        if let Some(last) = slug.rsplit('-').next() {
            if !last.is_empty() {
                return last.to_string();
            }
        }
    }
    "global".to_string()
}

fn compact_snippet(text: &str, max_chars: usize) -> String {
    let one = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= max_chars {
        one
    } else {
        let mut s: String = one.chars().take(max_chars).collect();
        s.push('…');
        s
    }
}

// ============================================================================
// GRANULAR USAGE BREAKDOWN (MCP Tools · All Tools · Work Types · Models)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolUsageRow {
    pub server: String,
    pub tool: String,
    pub qualified: String,
    pub providers: Vec<String>,
    pub calls: u64,
    pub est_tokens: u64,
    pub avg_tokens_per_call: u64,
    pub share_pct: f64,
    pub errors: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolUsageRow {
    pub category: String,
    pub label_pt: String,
    pub label_en: String,
    pub tool_name: String,
    pub is_mcp: bool,
    pub providers: Vec<String>,
    pub calls: u64,
    pub est_tokens: u64,
    pub avg_tokens_per_call: u64,
    pub share_pct: f64,
    pub errors: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkTypeUsageRow {
    pub kind: String,
    pub label_pt: String,
    pub label_en: String,
    pub sessions: u64,
    pub billable_tokens: u64,
    pub share_pct: f64,
    pub est_usd: f64,
    pub top_provider: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelUsageRow {
    pub model: String,
    pub provider: String,
    pub sessions: u64,
    pub billable_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub share_pct: f64,
    pub est_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GranularSinkCallout {
    pub title_pt: String,
    pub title_en: String,
    pub detail_pt: String,
    pub detail_en: String,
    pub tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GranularUsageReport {
    pub window_days: u32,
    pub updated_at: String,
    pub sessions_scanned: u64,
    pub total_tool_calls: u64,
    pub total_tool_tokens: u64,
    pub total_mcp_calls: u64,
    pub total_mcp_tokens: u64,
    pub total_billable_tokens: u64,
    pub mcp_tools: Vec<McpToolUsageRow>,
    pub tools: Vec<ToolUsageRow>,
    pub tool_categories: Vec<ToolUsageRow>,
    pub work_types: Vec<WorkTypeUsageRow>,
    pub models: Vec<ModelUsageRow>,
    pub top_sinks: Vec<GranularSinkCallout>,
}

#[derive(Default)]
struct ToolAcc {
    calls: u64,
    est_tokens: u64,
    errors: u64,
    providers: HashSet<String>,
}

#[derive(Default)]
struct WorkAcc {
    sessions: u64,
    billable_tokens: u64,
    est_usd: f64,
    by_provider: HashMap<String, u64>,
}

#[derive(Default)]
struct ModelAcc {
    provider: String,
    sessions: u64,
    billable_tokens: u64,
    cache_read_tokens: u64,
    output_tokens: u64,
    est_usd: f64,
}

#[derive(Default)]
struct GranularBuilder {
    sessions_scanned: u64,
    tools: HashMap<String, ToolAcc>,
    work_types: HashMap<&'static str, WorkAcc>,
    models: HashMap<String, ModelAcc>,
}

impl GranularBuilder {
    fn record_tool(&mut self, provider: &str, raw_name: &str, est_tokens: u64, is_err: bool, count_call: bool) {
        let name = raw_name.trim();
        if name.is_empty() {
            return;
        }
        let e = self.tools.entry(name.to_string()).or_default();
        if count_call {
            e.calls += 1;
        }
        e.est_tokens = e.est_tokens.saturating_add(est_tokens);
        if is_err {
            e.errors += 1;
        }
        e.providers.insert(provider.to_string());
    }

    fn record_session_with_models(
        &mut self,
        provider: &str,
        prompt_hint: &str,
        model_slices: &HashMap<String, (u64, u64, u64)>,
    ) {
        let mut tot_billable = 0u64;
        let mut tot_cr = 0u64;
        let mut tot_out = 0u64;
        for (b, cr, o) in model_slices.values() {
            tot_billable = tot_billable.saturating_add(*b);
            tot_cr = tot_cr.saturating_add(*cr);
            tot_out = tot_out.saturating_add(*o);
        }
        if tot_billable == 0 && tot_cr == 0 && tot_out == 0 {
            return;
        }
        self.sessions_scanned += 1;
        let rate_per_m = crate::economics::blended_provider_usd_per_mtok(provider);
        let usd = (tot_billable as f64 / 1_000_000.0) * rate_per_m;

        let kind = classify_work_type(prompt_hint);
        let w = self.work_types.entry(kind).or_default();
        w.sessions += 1;
        w.billable_tokens = w.billable_tokens.saturating_add(tot_billable);
        w.est_usd += usd;
        *w.by_provider.entry(provider.to_string()).or_default() += tot_billable;

        // M14-14: Attribute usage per actual model slice instead of crediting entire session to one model!
        for (raw_m, (b, cr, o)) in model_slices {
            if *b == 0 && *cr == 0 && *o == 0 {
                continue;
            }
            let m_name = if raw_m.trim().is_empty() || raw_m.starts_with('<') {
                match provider {
                    "claude" => "claude",
                    "codex" => "codex",
                    _ => "antigravity",
                }
            } else {
                raw_m.trim()
            };
            let m_key = format!("{provider}::{m_name}");
            let m = self.models.entry(m_key).or_default();
            m.provider = provider.to_string();
            m.sessions += 1;
            m.billable_tokens = m.billable_tokens.saturating_add(*b);
            m.cache_read_tokens = m.cache_read_tokens.saturating_add(*cr);
            m.output_tokens = m.output_tokens.saturating_add(*o);
            m.est_usd += (*b as f64 / 1_000_000.0) * rate_per_m;
        }
    }

    fn finish(self, days: u32) -> GranularUsageReport {
        let total_tool_calls: u64 = self.tools.values().map(|v| v.calls).sum();
        let total_tool_tokens: u64 = self.tools.values().map(|v| v.est_tokens).sum();
        let total_billable_tokens: u64 = self.models.values().map(|v| v.billable_tokens).sum();

        let mut mcp_tools: Vec<McpToolUsageRow> = Vec::new();
        let mut all_tools: Vec<ToolUsageRow> = Vec::new();
        let mut by_cat: HashMap<&'static str, ToolAcc> = HashMap::new();
        let mut total_mcp_calls = 0u64;
        let mut total_mcp_tokens = 0u64;

        for (raw_name, acc) in self.tools {
            let mut provs: Vec<String> = acc.providers.into_iter().collect();
            provs.sort();
            let avg = if acc.calls > 0 { acc.est_tokens / acc.calls } else { 0 };
            let share = if total_tool_tokens > 0 {
                ((acc.est_tokens as f64 / total_tool_tokens as f64) * 1000.0).round() / 10.0
            } else {
                0.0
            };
            let mcp_parsed = parse_mcp_tool_name(&raw_name);
            let is_mcp = mcp_parsed.is_some();
            let (cat_id, cat_pt, cat_en) = classify_tool_category(&raw_name, is_mcp);

            let cat_entry = by_cat.entry(cat_id).or_default();
            cat_entry.calls += acc.calls;
            cat_entry.est_tokens = cat_entry.est_tokens.saturating_add(acc.est_tokens);
            cat_entry.errors += acc.errors;
            for p in &provs {
                cat_entry.providers.insert(p.clone());
            }

            if let Some((server, tool)) = mcp_parsed {
                total_mcp_calls += acc.calls;
                total_mcp_tokens = total_mcp_tokens.saturating_add(acc.est_tokens);
                mcp_tools.push(McpToolUsageRow {
                    qualified: format!("{server}/{tool}"),
                    server,
                    tool,
                    providers: provs.clone(),
                    calls: acc.calls,
                    est_tokens: acc.est_tokens,
                    avg_tokens_per_call: avg,
                    share_pct: 0.0,
                    errors: acc.errors,
                });
            }

            all_tools.push(ToolUsageRow {
                category: cat_id.to_string(),
                label_pt: cat_pt.to_string(),
                label_en: cat_en.to_string(),
                tool_name: raw_name,
                is_mcp,
                providers: provs,
                calls: acc.calls,
                est_tokens: acc.est_tokens,
                avg_tokens_per_call: avg,
                share_pct: share,
                errors: acc.errors,
            });
        }

        for row in &mut mcp_tools {
            row.share_pct = if total_mcp_tokens > 0 {
                ((row.est_tokens as f64 / total_mcp_tokens as f64) * 1000.0).round() / 10.0
            } else {
                0.0
            };
        }
        mcp_tools.sort_by(|a, b| b.est_tokens.cmp(&a.est_tokens).then_with(|| b.calls.cmp(&a.calls)));
        mcp_tools.truncate(25);

        all_tools.sort_by(|a, b| b.est_tokens.cmp(&a.est_tokens).then_with(|| b.calls.cmp(&a.calls)));
        all_tools.truncate(25);

        let mut tool_categories: Vec<ToolUsageRow> = by_cat
            .into_iter()
            .map(|(cat_id, acc)| {
                let (pt, en) = tool_category_labels(cat_id);
                let mut provs: Vec<String> = acc.providers.into_iter().collect();
                provs.sort();
                let avg = if acc.calls > 0 { acc.est_tokens / acc.calls } else { 0 };
                let share = if total_tool_tokens > 0 {
                    ((acc.est_tokens as f64 / total_tool_tokens as f64) * 1000.0).round() / 10.0
                } else {
                    0.0
                };
                ToolUsageRow {
                    category: cat_id.to_string(),
                    label_pt: pt.to_string(),
                    label_en: en.to_string(),
                    tool_name: en.to_string(),
                    is_mcp: cat_id == "mcp",
                    providers: provs,
                    calls: acc.calls,
                    est_tokens: acc.est_tokens,
                    avg_tokens_per_call: avg,
                    share_pct: share,
                    errors: acc.errors,
                }
            })
            .collect();
        tool_categories.sort_by(|a, b| b.est_tokens.cmp(&a.est_tokens));

        let mut work_types: Vec<WorkTypeUsageRow> = self
            .work_types
            .into_iter()
            .map(|(kind, acc)| {
                let (pt, en) = work_type_labels(kind);
                let top_provider = acc
                    .by_provider
                    .into_iter()
                    .max_by_key(|(_, t)| *t)
                    .map(|(p, _)| p)
                    .unwrap_or_else(|| "claude".into());
                let share = if total_billable_tokens > 0 {
                    ((acc.billable_tokens as f64 / total_billable_tokens as f64) * 1000.0).round() / 10.0
                } else {
                    0.0
                };
                WorkTypeUsageRow {
                    kind: kind.to_string(),
                    label_pt: pt.to_string(),
                    label_en: en.to_string(),
                    sessions: acc.sessions,
                    billable_tokens: acc.billable_tokens,
                    share_pct: share,
                    est_usd: (acc.est_usd * 100.0).round() / 100.0,
                    top_provider,
                }
            })
            .collect();
        work_types.sort_by(|a, b| b.billable_tokens.cmp(&a.billable_tokens));

        let mut models: Vec<ModelUsageRow> = self
            .models
            .into_iter()
            .map(|(m_key, acc)| {
                let model = m_key
                    .split_once("::")
                    .map(|(_, m)| m.to_string())
                    .unwrap_or(m_key);
                let share = if total_billable_tokens > 0 {
                    ((acc.billable_tokens as f64 / total_billable_tokens as f64) * 1000.0).round() / 10.0
                } else {
                    0.0
                };
                ModelUsageRow {
                    model,
                    provider: acc.provider,
                    sessions: acc.sessions,
                    billable_tokens: acc.billable_tokens,
                    cache_read_tokens: acc.cache_read_tokens,
                    output_tokens: acc.output_tokens,
                    share_pct: share,
                    est_usd: (acc.est_usd * 100.0).round() / 100.0,
                }
            })
            .collect();
        models.sort_by(|a, b| b.billable_tokens.cmp(&a.billable_tokens));
        models.truncate(15);

        let mut top_sinks: Vec<GranularSinkCallout> = Vec::new();
        if let Some(top_mcp) = mcp_tools.first() {
            let calls_pt = if top_mcp.calls == 1 { "chamada" } else { "chamadas" };
            let calls_en = if top_mcp.calls == 1 { "call" } else { "calls" };
            top_sinks.push(GranularSinkCallout {
                title_pt: format!("Maior ferramenta MCP: {}", top_mcp.qualified),
                title_en: format!("Top MCP tool: {}", top_mcp.qualified),
                detail_pt: format!(
                    "{} {calls_pt} (~{} tok no total, média de {} tok/chamada).",
                    fmt_count_short(top_mcp.calls),
                    fmt_tok_short(top_mcp.est_tokens),
                    fmt_tok_short(top_mcp.avg_tokens_per_call)
                ),
                detail_en: format!(
                    "{} {calls_en} (~{} tok total, avg {} tok/call).",
                    fmt_count_short(top_mcp.calls),
                    fmt_tok_short(top_mcp.est_tokens),
                    fmt_tok_short(top_mcp.avg_tokens_per_call)
                ),
                tokens: top_mcp.est_tokens,
            });
        }
        if let Some(top_cat) = tool_categories.first() {
            let calls_pt = if top_cat.calls == 1 { "chamada" } else { "chamadas" };
            let calls_en = if top_cat.calls == 1 { "call" } else { "calls" };
            top_sinks.push(GranularSinkCallout {
                title_pt: format!("Categoria mais pesada: {}", top_cat.label_pt),
                title_en: format!("Heaviest tool category: {}", top_cat.label_en),
                detail_pt: format!(
                    "{:.1}% do volume de ferramentas ({} {calls_pt}).",
                    top_cat.share_pct,
                    fmt_count_short(top_cat.calls)
                ),
                detail_en: format!(
                    "{:.1}% of tool payload volume ({} {calls_en}).",
                    top_cat.share_pct,
                    fmt_count_short(top_cat.calls)
                ),
                tokens: top_cat.est_tokens,
            });
        }
        if let Some(top_wt) = work_types.first() {
            let sess_pt = if top_wt.sessions == 1 { "sessão" } else { "sessões" };
            let sess_en = if top_wt.sessions == 1 { "session" } else { "sessions" };
            top_sinks.push(GranularSinkCallout {
                title_pt: format!("Tipo de trabalho dominante: {}", top_wt.label_pt),
                title_en: format!("Top work type: {}", top_wt.label_en),
                detail_pt: format!(
                    "{:.1}% dos tokens faturáveis em {} {sess_pt} (~US$ {:.0} em API).",
                    top_wt.share_pct, top_wt.sessions, top_wt.est_usd
                ),
                detail_en: format!(
                    "{:.1}% of billable tokens across {} {sess_en} (~${:.0} API).",
                    top_wt.share_pct, top_wt.sessions, top_wt.est_usd
                ),
                tokens: top_wt.billable_tokens,
            });
        }

        GranularUsageReport {
            window_days: days,
            updated_at: Utc::now().to_rfc3339(),
            sessions_scanned: self.sessions_scanned,
            total_tool_calls,
            total_tool_tokens,
            total_mcp_calls,
            total_mcp_tokens,
            total_billable_tokens,
            mcp_tools,
            tools: all_tools,
            tool_categories,
            work_types,
            models,
            top_sinks,
        }
    }
}

fn fmt_tok_short(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 10_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn fmt_count_short(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(*b as char);
    }
    out
}

fn clean_mcp_server_label(srv: &str) -> String {
    let s = srv.trim().trim_matches('"').trim();
    // Shorten raw 36-char UUID connector IDs (e.g. Claude plugin connectors) to calm readable labels
    let is_uuid = s.len() == 36
        && s.as_bytes()[8] == b'-'
        && s.as_bytes()[13] == b'-'
        && s.as_bytes()[18] == b'-'
        && s.as_bytes()[23] == b'-'
        && s.chars().all(|c| c == '-' || c.is_ascii_hexdigit());
    if is_uuid {
        format!("plugin:{}", &s[..6])
    } else if s.is_empty() {
        "mcp".to_string()
    } else {
        s.to_string()
    }
}

fn parse_mcp_tool_name(raw: &str) -> Option<(String, String)> {
    if let Some(rest) = raw.strip_prefix("mcp__") {
        if let Some((srv, tool)) = rest.split_once("__") {
            return Some((
                clean_mcp_server_label(srv),
                tool.trim().trim_matches('"').trim().to_string(),
            ));
        }
        return Some(("mcp".to_string(), rest.trim().trim_matches('"').trim().to_string()));
    }
    if let Some(rest) = raw.strip_prefix("codex_apps/") {
        return Some(("codex_apps".to_string(), rest.trim().to_string()));
    }
    None
}

fn tool_category_labels(cat: &str) -> (&'static str, &'static str) {
    match cat {
        "read_files" => ("Leitura de arquivos", "Read & Files"),
        "shell" => ("Terminal & comandos", "Shell & Terminal"),
        "edit_write" => ("Edição de código", "Edit & Write"),
        "search" => ("Busca no código", "Search & Find"),
        "mcp" => ("Ferramentas MCP", "MCP Tools"),
        "subagents" => ("Subagentes & swarm", "Subagents & Swarm"),
        "web_browser" => ("Web & navegador", "Web & Browser"),
        _ => ("Planejamento & outros", "Planning & Other"),
    }
}

fn classify_tool_category(raw: &str, is_mcp: bool) -> (&'static str, &'static str, &'static str) {
    if is_mcp {
        let (pt, en) = tool_category_labels("mcp");
        return ("mcp", pt, en);
    }
    let low = raw.to_ascii_lowercase();
    let cat = if matches!(
        low.as_str(),
        "read" | "read_file" | "view_file" | "list_dir" | "find_by_name" | "notebookread"
    ) || low.contains("read_file")
    {
        "read_files"
    } else if matches!(
        low.as_str(),
        "bash" | "exec" | "exec_command" | "run_command" | "write_stdin" | "command_status" | "shell"
    ) {
        "shell"
    } else if matches!(
        low.as_str(),
        "edit"
            | "write"
            | "multiedit"
            | "edit_file"
            | "write_file"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "apply_patch"
            | "notebookedit"
    ) {
        "edit_write"
    } else if matches!(
        low.as_str(),
        "grep" | "glob" | "grep_search" | "codebase_search" | "search_code" | "find_files"
    ) {
        "search"
    } else if matches!(
        low.as_str(),
        "agent" | "task" | "invoke_subagent" | "spawn_agent" | "wait" | "send_message" | "swarm" | "run_workflow"
    ) {
        "subagents"
    } else if matches!(
        low.as_str(),
        "websearch" | "webfetch" | "search_web" | "read_url_content"
    ) || low.starts_with("browser")
    {
        "web_browser"
    } else {
        "other"
    };
    let (pt, en) = tool_category_labels(cat);
    (cat, pt, en)
}

fn work_type_labels(kind: &str) -> (&'static str, &'static str) {
    match kind {
        "testing_qa" => ("Testes & QA", "Testing & QA"),
        "review_audit" => ("Revisão & Auditoria", "Review & Audit"),
        "debugging" => ("Correção de bugs", "Debugging & Fixes"),
        "ui_frontend" => ("Interface & Design", "UI & Frontend"),
        "devops_deploy" => ("Deploy & Infra", "DevOps & Deploy"),
        "refactoring" => ("Refatoração & Polimento", "Refactoring & Polish"),
        "planning_research" => ("Planejamento & Pesquisa", "Planning & Research"),
        _ => ("Desenvolvimento", "Feature Coding"),
    }
}

fn has_word(haystack: &str, needle: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() || hb.len() < nb.len() {
        return false;
    }
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut start = 0usize;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let left_ok = abs == 0 || !is_word(hb[abs - 1]);
        let right_idx = abs + nb.len();
        let right_ok = right_idx >= hb.len() || !is_word(hb[right_idx]);
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn classify_work_type(hint: &str) -> &'static str {
    let low = hint.to_ascii_lowercase();
    if [
        "adversarial",
        "audit",
        "revis",
        "review",
        "council",
        "security",
        "critique",
        "hardening",
    ]
    .iter()
    .any(|k| low.contains(k))
    {
        "review_audit"
    } else if has_word(&low, "qa")
        || [
            "vitest",
            "pytest",
            "playwright",
            "cargo test",
            "unit test",
            "e2e",
            "benchmark",
            "arena",
            "testes",
        ]
        .iter()
        .any(|k| low.contains(k))
    {
        "testing_qa"
    } else if has_word(&low, "fix")
        || has_word(&low, "bug")
        || [
            "crash",
            "erro",
            "error",
            "fail",
            "debug",
            "broken",
            "timeout",
            "stall",
            "trav",
            "not finishing",
        ]
        .iter()
        .any(|k| low.contains(k))
    {
        "debugging"
    } else if has_word(&low, "ui")
        || has_word(&low, "ux")
        || has_word(&low, "css")
        || has_word(&low, "html")
        || [
            "design",
            "dashboard",
            "landing",
            "frontend",
            "layout",
            "dark mode",
            "drawer",
            "modal",
            "pagina",
            "página",
        ]
        .iter()
        .any(|k| low.contains(k))
    {
        "ui_frontend"
    } else if has_word(&low, "ssh")
        || [
            "deploy",
            "docker",
            "hetzner",
            "nginx",
            "caddy",
            "stripe",
            "release",
            "ci/cd",
            "server",
        ]
        .iter()
        .any(|k| low.contains(k))
    {
        "devops_deploy"
    } else if [
        "refactor",
        "cleanup",
        "migrat",
        "simplif",
        "dedup",
        "polish",
        "kaizen",
    ]
    .iter()
    .any(|k| low.contains(k))
    {
        "refactoring"
    } else if has_word(&low, "plan")
        || has_word(&low, "spec")
        || has_word(&low, "prd")
        || [
            "research",
            "pesquis",
            "brainstorm",
            "roadmap",
            "monetiz",
            "architect",
        ]
        .iter()
        .any(|k| low.contains(k))
    {
        "planning_research"
    } else {
        "feature_coding"
    }
}

/// M14-15: Read a single JSONL line capped at `max_bytes` so mega base64 screenshot blobs never spike RAM.
/// Returns `Ok(None)` on EOF, `Ok(Some(line))` for lines within budget, or `Ok(Some(empty))` if skipped.
fn read_bounded_jsonl_line<R: BufRead>(reader: &mut R, buf: &mut Vec<u8>, max_bytes: usize) -> Result<bool> {
    buf.clear();
    let mut total = 0usize;
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            return Ok(total > 0);
        }
        if let Some(nl) = avail.iter().position(|&b| b == b'\n') {
            let take = nl + 1;
            if total + take <= max_bytes {
                buf.extend_from_slice(&avail[..nl]);
            } else {
                buf.clear();
            }
            reader.consume(take);
            return Ok(true);
        }
        let len = avail.len();
        if total + len <= max_bytes {
            buf.extend_from_slice(avail);
        } else {
            buf.clear();
        }
        total += len;
        reader.consume(len);
    }
}

fn codex_output_is_error(out_str: &str) -> bool {
    if out_str.starts_with("Error:") || out_str.starts_with("error:") {
        return true;
    }
    // Check structured JSON exit_code != 0 (C14-L-03)
    if out_str.trim_start().starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(out_str) {
            if let Some(code) = v
                .get("exit_code")
                .or_else(|| v.pointer("/metadata/exit_code"))
                .and_then(|c| c.as_i64())
            {
                return code != 0;
            }
        }
    }
    for prefix in ["Exit code: ", "Process exited with code "] {
        if let Some(idx) = out_str.find(prefix) {
            let tail = &out_str[idx + prefix.len()..];
            let digits: String = tail.chars().take_while(|c| c.is_ascii_digit() || *c == '-').collect();
            if let Ok(code) = digits.parse::<i64>() {
                return code != 0;
            }
        }
    }
    false
}

fn json_payload_tokens(v: &Value) -> u64 {
    let bytes = match v {
        Value::String(s) => s.len(),
        Value::Null => 0,
        other => other.to_string().len(),
    };
    ((bytes as u64) / 4).max(16)
}

/// Scans recent Claude, Codex, and Antigravity session transcripts to attribute token volume
/// to individual MCP tools, built-in tool categories, work types, and models.
pub fn compute_granular_usage_report(window_days: u32) -> GranularUsageReport {
    let days = window_days.clamp(1, 90);
    let cache = GRANULAR_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some((at, rep)) = guard.get(&days) {
            if at.elapsed().as_secs() < 45 {
                return rep.clone();
            }
        }
    }
    // M14-15: Single-flight serialization on cold misses so concurrent requests share one disk scan!
    let _scan_guard = GRANULAR_SCAN_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .ok();
    if let Ok(guard) = cache.lock() {
        if let Some((at, rep)) = guard.get(&days) {
            if at.elapsed().as_secs() < 45 {
                return rep.clone();
            }
        }
    }

    let cutoff = Utc::now() - Duration::days(days as i64);
    let mut builder = GranularBuilder::default();

    if let Some(home) = dirs::home_dir() {
        // 1. Claude Code JSONLs (top 80 most recent in window)
        let claude_root = home.join(".claude").join("projects");
        if claude_root.is_dir() {
            let mut files: Vec<(DateTime<Utc>, PathBuf)> = WalkDir::new(&claude_root)
                .max_depth(3)
                .into_iter()
                .flatten()
                .filter(|e| e.file_type().is_file() && e.path().extension().and_then(|s| s.to_str()) == Some("jsonl"))
                .filter_map(|e| file_mtime_utc(e.path()).filter(|mt| *mt >= cutoff).map(|mt| (mt, e.path().to_path_buf())))
                .collect();
            files.sort_by(|a, b| b.0.cmp(&a.0));
            for (_, p) in files.into_iter().take(80) {
                let _ = parse_claude_file_granular(&p, cutoff, &mut builder);
            }
        }

        // 2. Codex JSONLs (top 80 most recent in window)
        let codex_root = home.join(".codex").join("sessions");
        if codex_root.is_dir() {
            let mut files: Vec<(DateTime<Utc>, PathBuf)> = WalkDir::new(&codex_root)
                .max_depth(5)
                .into_iter()
                .flatten()
                .filter(|e| e.file_type().is_file() && e.path().extension().and_then(|s| s.to_str()) == Some("jsonl"))
                .filter_map(|e| file_mtime_utc(e.path()).filter(|mt| *mt >= cutoff).map(|mt| (mt, e.path().to_path_buf())))
                .collect();
            files.sort_by(|a, b| b.0.cmp(&a.0));
            for (_, p) in files.into_iter().take(80) {
                let _ = parse_codex_file_granular(&p, cutoff, &mut builder);
            }
        }

        // 3. Antigravity transcripts (top 80 most recent in window)
        let agy_root = home.join(".gemini").join("antigravity").join("brain");
        if let Ok(rd) = std::fs::read_dir(&agy_root) {
            let mut files: Vec<(DateTime<Utc>, PathBuf)> = rd
                .flatten()
                .map(|e| e.path().join(".system_generated").join("logs").join("transcript.jsonl"))
                .filter(|p| p.is_file())
                .filter_map(|p| file_mtime_utc(&p).filter(|mt| *mt >= cutoff).map(|mt| (mt, p)))
                .collect();
            files.sort_by(|a, b| b.0.cmp(&a.0));
            for (_, p) in files.into_iter().take(80) {
                let _ = parse_antigravity_file_granular(&p, cutoff, &mut builder);
            }
        }
    }

    let report = builder.finish(days);
    if let Ok(mut guard) = cache.lock() {
        guard.insert(days, (Instant::now(), report.clone()));
    }
    report
}

const MAX_GRANULAR_LINE_BYTES: usize = 256 * 1024;

fn parse_claude_file_granular(
    path: &Path,
    cutoff: DateTime<Utc>,
    builder: &mut GranularBuilder,
) -> Result<()> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut line_buf = Vec::with_capacity(8192);
    // (inp, cw, cr, out, model)
    let mut by_msg: HashMap<String, (u64, u64, u64, u64, String)> = HashMap::new();
    let mut seen_tool_ids: HashSet<String> = HashSet::new();
    let mut seen_result_ids: HashSet<String> = HashSet::new();
    let mut id_to_tool: HashMap<String, String> = HashMap::new();
    let mut anon_idx = 0u64;
    let mut first_user = String::new();

    while read_bounded_jsonl_line(&mut reader, &mut line_buf, MAX_GRANULAR_LINE_BYTES)? {
        if line_buf.is_empty() {
            continue;
        }
        let line = String::from_utf8_lossy(&line_buf);
        let has_tool = line.contains("\"tool_use\"") || line.contains("\"tool_result\"");
        let has_usage = line.contains("\"output_tokens\"");
        let need_user = first_user.is_empty() && line.contains("\"user\"");
        if !has_tool && !has_usage && !need_user {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let upper_bound = Utc::now() + Duration::seconds(60);
        let ts_in_window = ts_strictly_in_window(
            v.get("timestamp").and_then(|x| x.as_str()),
            cutoff,
            upper_bound,
        );

        let msg = v.get("message").unwrap_or(&v);
        if let Some(arr) = msg.get("content").and_then(|c| c.as_array()) {
            for item in arr {
                let ctype = item.get("type").and_then(|x| x.as_str()).unwrap_or("");
                if ctype == "tool_use" {
                    let tid = item.get("id").and_then(|x| x.as_str()).unwrap_or("");
                    let name = item.get("name").and_then(|x| x.as_str()).unwrap_or("");
                    if !name.is_empty() {
                        // M15-07: Retire completed calls via `.remove()`, preventing map saturation in huge sessions!
                        if !tid.is_empty() && id_to_tool.len() < 8192 {
                            id_to_tool.insert(tid.to_string(), name.to_string());
                        }
                        if ts_in_window && (tid.is_empty() || seen_tool_ids.insert(tid.to_string())) {
                            let tok = item.get("input").map(json_payload_tokens).unwrap_or(20);
                            builder.record_tool("claude", name, tok, false, true);
                        }
                    }
                } else if ctype == "tool_result" {
                    let tid = item.get("tool_use_id").and_then(|x| x.as_str()).unwrap_or("");
                    if !tid.is_empty() {
                        let mapped = id_to_tool.remove(tid);
                        if ts_in_window && seen_result_ids.insert(tid.to_string()) {
                            if let Some(name) = mapped {
                                let tok = item.get("content").map(json_payload_tokens).unwrap_or(16);
                                let is_err = item.get("is_error").and_then(|x| x.as_bool()).unwrap_or(false);
                                builder.record_tool("claude", &name, tok, is_err, false);
                            }
                        }
                    }
                }
            }
        }
        if !ts_in_window {
            continue;
        }
        if first_user.is_empty() && v.get("type").and_then(|x| x.as_str()) == Some("user") {
            if let Some(txt) = extract_claude_text(v.pointer("/message/content")) {
                if !txt.starts_with("<system-reminder") && !txt.starts_with("<local-command") && txt.len() > 6 {
                    first_user = compact_snippet(&txt, 220);
                }
            }
        }
        if let Some(usage) = msg.get("usage") {
            let inp = usage.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
            let cw = usage.get("cache_creation_input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
            let cr = usage.get("cache_read_input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
            let out = usage.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
            let m_str = msg
                .get("model")
                .and_then(|x| x.as_str())
                .filter(|m| !m.is_empty() && !m.starts_with('<'))
                .unwrap_or("claude")
                .to_string();
            let key = msg
                .get("id")
                .and_then(|x| x.as_str())
                .map(String::from)
                .unwrap_or_else(|| {
                    anon_idx += 1;
                    format!("anon_{anon_idx}")
                });
            let entry = by_msg.entry(key).or_insert((0, 0, 0, 0, m_str.clone()));
            if out >= entry.3 {
                *entry = (inp, cw, cr, out, m_str);
            }
        }
    }

    let mut per_model: HashMap<String, (u64, u64, u64)> = HashMap::new();
    for (i, cw, cr, o, m) in by_msg.into_values() {
        let e = per_model.entry(m).or_default();
        e.0 = e.0.saturating_add(i + cw + o);
        e.1 = e.1.saturating_add(cr);
        e.2 = e.2.saturating_add(o);
    }
    builder.record_session_with_models("claude", &first_user, &per_model);
    Ok(())
}

fn parse_codex_file_granular(
    path: &Path,
    cutoff: DateTime<Utc>,
    builder: &mut GranularBuilder,
) -> Result<()> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut line_buf = Vec::with_capacity(8192);
    let mut prev_counters: Option<(u64, u64, u64, u64)> = None;
    let mut cur_model = "codex".to_string();
    let mut first_user = String::new();
    let mut call_to_tool: HashMap<String, String> = HashMap::new();
    let mut seen_calls: HashSet<String> = HashSet::new();
    let mut seen_outputs: HashSet<String> = HashSet::new();
    let mut per_model: HashMap<String, (u64, u64, u64)> = HashMap::new();

    while read_bounded_jsonl_line(&mut reader, &mut line_buf, MAX_GRANULAR_LINE_BYTES)? {
        if line_buf.is_empty() {
            continue;
        }
        let line = String::from_utf8_lossy(&line_buf);
        let interesting = line.contains("\"token_count\"")
            || line.contains("\"function_call")
            || line.contains("\"custom_tool_call")
            || line.contains("\"thread_settings\"")
            || (first_user.is_empty() && line.contains("\"user_message\""));
        if !interesting {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        // M14-12 + H15-06: Strict bounded timestamp parsing (rejects missing/malformed/future timestamps!)
        let upper_bound = Utc::now() + Duration::seconds(60);
        let ts_in_window = ts_strictly_in_window(
            v.get("timestamp").and_then(|x| x.as_str()),
            cutoff,
            upper_bound,
        );

        let ptype = v.pointer("/payload/type").and_then(|x| x.as_str()).unwrap_or("");
        if ptype == "thread_settings_applied" {
            if let Some(m) = v.pointer("/payload/thread_settings/model").and_then(|x| x.as_str()) {
                if !m.is_empty() && m != "codex-auto-review" {
                    cur_model = m.to_string();
                }
            }
        } else if ts_in_window && first_user.is_empty() && ptype == "user_message" {
            if let Some(msg) = v.pointer("/payload/message").and_then(|x| x.as_str()) {
                first_user = compact_snippet(msg, 220);
            }
        } else if ptype == "function_call" || ptype == "custom_tool_call" {
            let name = v.pointer("/payload/name").and_then(|x| x.as_str()).unwrap_or("");
            let cid = v.pointer("/payload/call_id").and_then(|x| x.as_str()).unwrap_or("");
            if !name.is_empty() {
                if !cid.is_empty() && call_to_tool.len() < 8192 {
                    call_to_tool.insert(cid.to_string(), name.to_string());
                }
                if ts_in_window && (cid.is_empty() || seen_calls.insert(cid.to_string())) {
                    let arg_v = v.pointer("/payload/arguments").or_else(|| v.pointer("/payload/input"));
                    let tok = arg_v.map(json_payload_tokens).unwrap_or(20);
                    builder.record_tool("codex", name, tok, false, true);
                }
            }
        } else if ptype == "function_call_output" || ptype == "custom_tool_call_output" {
            let cid = v.pointer("/payload/call_id").and_then(|x| x.as_str()).unwrap_or("");
            if !cid.is_empty() {
                let mapped = call_to_tool.remove(cid);
                if ts_in_window && seen_outputs.insert(cid.to_string()) {
                    if let Some(name) = mapped {
                        let out_v = v.pointer("/payload/output");
                        let tok = out_v.map(json_payload_tokens).unwrap_or(16);
                        let out_str = out_v.and_then(|x| x.as_str()).unwrap_or("");
                        let is_err = codex_output_is_error(out_str);
                        builder.record_tool("codex", &name, tok, is_err, false);
                    }
                }
            }
        } else if ptype == "token_count" {
            // H16-05: Only valid non-future timestamps may update `prev_counters` baseline!
            let Some(ev_ts) = parse_bounded_timestamp(v.get("timestamp").and_then(|x| x.as_str()), upper_bound) else {
                continue;
            };
            if let Some(tot) = v.pointer("/payload/info/total_token_usage") {
                let raw_in = tot.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                let cr = tot.get("cached_input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                let cw = tot.get("cache_write_input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                let out = tot.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                let fresh_in = raw_in.saturating_sub(cr);
                // M14-12 + M14-14 + H16-05: Per-event positive deltas handle counter resets cleanly without invalid-event contamination!
                if ev_ts >= cutoff {
                    let (di, dcw, dcr, dout) = match prev_counters {
                        Some((pi, pcw, pcr, po)) => {
                            let reset = fresh_in < pi || out < po;
                            if reset {
                                (fresh_in, cw, cr, out)
                            } else {
                                (
                                    fresh_in.saturating_sub(pi),
                                    cw.saturating_sub(pcw),
                                    cr.saturating_sub(pcr),
                                    out.saturating_sub(po),
                                )
                            }
                        }
                        None => (fresh_in, cw, cr, out),
                    };
                    let e = per_model.entry(cur_model.clone()).or_default();
                    e.0 = e.0.saturating_add(di + dcw + dout);
                    e.1 = e.1.saturating_add(dcr);
                    e.2 = e.2.saturating_add(dout);
                }
                prev_counters = Some((fresh_in, cw, cr, out));
            }
        }
    }

    builder.record_session_with_models("codex", &first_user, &per_model);
    Ok(())
}

fn parse_antigravity_file_granular(
    path: &Path,
    cutoff: DateTime<Utc>,
    builder: &mut GranularBuilder,
) -> Result<()> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut line_buf = Vec::with_capacity(8192);
    let mut per_model: HashMap<String, (u64, u64, u64)> = HashMap::new();
    let mut first_user = String::new();
    // M16-03: Map exact expected result `step_index -> tool_name` so missing, duplicated, or
    // reordered Antigravity GENERIC steps never misattribute to the wrong tool!
    let mut pending_by_step: HashMap<i64, String> = HashMap::new();

    while read_bounded_jsonl_line(&mut reader, &mut line_buf, MAX_GRANULAR_LINE_BYTES)? {
        if line_buf.is_empty() {
            continue;
        }
        let line = String::from_utf8_lossy(&line_buf);
        let is_planner = line.contains("\"PLANNER_RESPONSE\"");
        let is_generic = line.contains("\"GENERIC\"");
        let is_user = first_user.is_empty() && line.contains("\"USER_INPUT\"");
        if !is_planner && !is_generic && !is_user {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let upper_bound = Utc::now() + Duration::seconds(60);
        let ts_in_window = ts_strictly_in_window(
            v.get("created_at").and_then(|x| x.as_str()),
            cutoff,
            upper_bound,
        );
        if !ts_in_window {
            continue;
        }
        let stype = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        if stype == "USER_INPUT" && first_user.is_empty() {
            if let Some(txt) = v.get("content").and_then(|x| x.as_str()) {
                first_user = compact_snippet(txt, 220);
            }
        } else if stype == "PLANNER_RESPONSE" {
            let inp = v.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
            let cr = v.get("cache_read_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
            let out = v.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
            let turn_model = v
                .get("model")
                .and_then(|x| x.as_str())
                .filter(|m| !m.is_empty())
                .unwrap_or("antigravity")
                .to_string();
            let e = per_model.entry(turn_model).or_default();
            e.0 = e.0.saturating_add(inp + out);
            e.1 = e.1.saturating_add(cr);
            e.2 = e.2.saturating_add(out);

            pending_by_step.clear();
            let planner_step = v.get("step_index").and_then(|x| x.as_i64());
            if let Some(tcs) = v.get("tool_calls").and_then(|x| x.as_array()) {
                for (idx, tc) in tcs.iter().enumerate() {
                    let raw = tc.get("name").and_then(|x| x.as_str()).unwrap_or("").trim();
                    if raw.is_empty() {
                        continue;
                    }
                    let normalized = if raw == "call_mcp_tool" {
                        let srv = tc
                            .pointer("/args/ServerName")
                            .and_then(|x| x.as_str())
                            .unwrap_or("mcp")
                            .trim()
                            .trim_matches('"')
                            .trim();
                        let tool = tc
                            .pointer("/args/ToolName")
                            .and_then(|x| x.as_str())
                            .unwrap_or("tool")
                            .trim()
                            .trim_matches('"')
                            .trim();
                        format!("mcp__{srv}__{tool}")
                    } else {
                        raw.to_string()
                    };
                    let tok = tc.get("args").map(json_payload_tokens).unwrap_or(20);
                    builder.record_tool("gemini", &normalized, tok, false, true);
                    if let Some(ps) = planner_step {
                        pending_by_step.insert(ps + 1 + idx as i64, normalized);
                    }
                }
            }
        } else if stype == "GENERIC" {
            // M16-03: Match each MODEL result strictly by its exact expected `step_index` and retire it once!
            if v.get("source").and_then(|x| x.as_str()) == Some("MODEL") {
                if let Some(gs) = v.get("step_index").and_then(|x| x.as_i64()) {
                    if let Some(tool_name) = pending_by_step.remove(&gs) {
                        let tok = v.get("content").map(json_payload_tokens).unwrap_or(16);
                        let is_err = v.get("status").and_then(|x| x.as_str()) == Some("ERROR");
                        builder.record_tool("gemini", &tool_name, tok, is_err, false);
                    }
                }
            }
        }
    }

    builder.record_session_with_models("gemini", &first_user, &per_model);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn parses_claude_codex_and_antigravity_token_usage_accurately() {
        let dir = std::env::temp_dir().join(format!("equinox_tel_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let now = Utc::now().to_rfc3339();
        let cutoff = Utc::now() - Duration::hours(1);

        // Claude deduplication by message.id (streaming chunk 1 -> chunk 2)
        let claude_f = dir.join("claude.jsonl");
        std::fs::write(
            &claude_f,
            format!(
                "{{\"type\":\"assistant\",\"timestamp\":\"{now}\",\"message\":{{\"id\":\"msg_1\",\"model\":\"claude-opus-5-5\",\"usage\":{{\"input_tokens\":100,\"cache_creation_input_tokens\":200,\"cache_read_input_tokens\":5000,\"output_tokens\":20}}}}}}\n\
                 {{\"type\":\"assistant\",\"timestamp\":\"{now}\",\"message\":{{\"id\":\"msg_1\",\"model\":\"claude-opus-5-5\",\"usage\":{{\"input_tokens\":100,\"cache_creation_input_tokens\":200,\"cache_read_input_tokens\":5000,\"output_tokens\":180}}}}}}\n"
            ),
        )
        .unwrap();
        let (ci, ccw, ccr, co, cm) = parse_claude_file_usage(&claude_f, cutoff).unwrap();
        assert_eq!((ci, ccw, ccr, co), (100, 200, 5000, 180));
        assert_eq!(cm.as_deref(), Some("claude-opus-5-5"));

        // Codex cumulative delta inside window
        let codex_f = dir.join("codex.jsonl");
        let old = (Utc::now() - Duration::days(3)).to_rfc3339();
        std::fs::write(
            &codex_f,
            format!(
                "{{\"timestamp\":\"{old}\",\"type\":\"session_meta\",\"payload\":{{\"session_id\":\"s1\"}}}}\n\
                 {{\"timestamp\":\"{old}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"total_token_usage\":{{\"input_tokens\":1000,\"cached_input_tokens\":800,\"cache_write_input_tokens\":0,\"output_tokens\":50}}}}}}}}\n\
                 {{\"timestamp\":\"{now}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"total_token_usage\":{{\"input_tokens\":1600,\"cached_input_tokens\":1100,\"cache_write_input_tokens\":0,\"output_tokens\":170}}}}}}}}\n"
            ),
        )
        .unwrap();
        let (xi, xcw, xcr, xo, _) = parse_codex_file_usage(&codex_f, cutoff).unwrap();
        // Old fresh = 200, new fresh = 500 -> delta fresh = 300; delta cache = 300; delta out = 120
        assert_eq!((xi, xcw, xcr, xo), (300, 0, 300, 120));

        // Antigravity PLANNER_RESPONSE
        let agy_f = dir.join("transcript.jsonl");
        std::fs::write(
            &agy_f,
            format!(
                "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{now}\",\"model\":\"gemini-4-hydrogen-high\",\"input_tokens\":4000,\"cache_read_tokens\":120000,\"output_tokens\":900}}\n"
            ),
        )
        .unwrap();
        let (gi, gcr, go, gm) = parse_antigravity_file_usage(&agy_f, cutoff).unwrap();
        assert_eq!((gi, gcr, go), (4000, 120000, 900));
        assert_eq!(gm.as_deref(), Some("gemini-4-hydrogen-high"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_handoff_capture_and_resume_roundtrip() {
        let dir = std::env::temp_dir().join(format!("equinox_hnd_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();
        let (tx, _) = broadcast::channel::<String>(16);

        let saved = capture_session_handoff(
            &db,
            &tx,
            CaptureHandoffReq {
                live_session_id: None,
                source_provider: Some("codex".into()),
                source_session_id: Some("sess_123".into()),
                target_provider: Some("claude".into()),
                project: Some("AcmeApp".into()),
                repo_path: Some(dir.to_string_lossy().to_string()),
                title: Some("Migração P2 Cloudbeds".into()),
                objective: Some("Finalizar adaptador de tarifas".into()),
                completed_summary: Some("Schema e rotas base concluídas".into()),
                pending_next_steps: Some("Rodar vitest e ajustar UI de tarifas".into()),
                touched_files: vec!["web/server/api/rates.js".into()],
                auto_wip_commit: false,
            },
        )
        .unwrap();

        assert_eq!(saved.status, "ready");
        assert!(saved.id.starts_with("hnd_"));
        assert!(saved.resume_prompt.contains("Finalizar adaptador de tarifas"));

        let (claimed, md) =
            resume_handoff_markdown(&db, &tx, Some(&saved.id), Some("AcmeApp"), "claude")
                .unwrap();
        assert_eq!(claimed.status, "claimed");
        assert_eq!(claimed.claimed_by.as_deref(), Some("claude"));
        assert!(md.contains("assumido por `claude`"));

        // R3-P2-02 + R4: Missing repository directory MUST fail closed on preview (never fake clean HEAD!)
        let missing_preview = preview_session_handoff_with_counts(CaptureHandoffReq {
            live_session_id: None,
            source_provider: Some("codex".into()),
            source_session_id: None,
            target_provider: Some("claude".into()),
            project: Some("MissingApp".into()),
            repo_path: Some(dir.join("nonexistent_checkout").to_string_lossy().to_string()),
            title: None,
            objective: None,
            completed_summary: None,
            pending_next_steps: None,
            touched_files: vec![],
            auto_wip_commit: false,
        });
        assert!(missing_preview.is_err(), "missing repo_path must fail closed instead of returning a clean-tree preview");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn granular_usage_parses_mcp_tools_builtin_tools_and_work_types() {
        let dir = std::env::temp_dir().join(format!("equinox_gran_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let now = Utc::now().to_rfc3339();
        let cutoff = Utc::now() - Duration::days(7);
        let mut b = GranularBuilder::default();

        // 1. Claude file with streaming duplicate tool_use id + MCP tool
        let cf = dir.join("claude_g.jsonl");
        std::fs::write(
            &cf,
            format!(
                "{{\"type\":\"user\",\"timestamp\":\"{now}\",\"message\":{{\"content\":\"Run adversarial security audit\"}}}}\n\
                 {{\"type\":\"assistant\",\"timestamp\":\"{now}\",\"message\":{{\"id\":\"m1\",\"model\":\"claude-opus-5-5\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"mcp__equinox__equinox_get_context\",\"input\":{{\"project\":\"Equinox\"}}}}],\"usage\":{{\"input_tokens\":1000,\"cache_creation_input_tokens\":500,\"cache_read_input_tokens\":8000,\"output_tokens\":200}}}}}}\n\
                 {{\"type\":\"assistant\",\"timestamp\":\"{now}\",\"message\":{{\"id\":\"m1\",\"model\":\"claude-opus-5-5\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"mcp__equinox__equinox_get_context\",\"input\":{{\"project\":\"Equinox\"}}}}],\"usage\":{{\"input_tokens\":1000,\"cache_creation_input_tokens\":500,\"cache_read_input_tokens\":8000,\"output_tokens\":300}}}}}}\n\
                 {{\"type\":\"user\",\"timestamp\":\"{now}\",\"message\":{{\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"t1\",\"content\":\"{}\"}}]}}}}\n",
                "x".repeat(400)
            ),
        )
        .unwrap();
        parse_claude_file_granular(&cf, cutoff, &mut b).unwrap();

        // 2. Antigravity file with call_mcp_tool + step_index-correlated GENERIC results + orphan missing-index event
        let af = dir.join("agy_g.jsonl");
        std::fs::write(
            &af,
            format!(
                "{{\"step_index\":1,\"source\":\"USER\",\"type\":\"USER_INPUT\",\"created_at\":\"{now}\",\"content\":\"Fix dashboard UI CSS modal\"}}\n\
                 {{\"step_index\":2,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{now}\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":3000,\"cache_read_tokens\":40000,\"output_tokens\":500,\"tool_calls\":[{{\"name\":\"call_mcp_tool\",\"args\":{{\"ServerName\":\"equinox\",\"ToolName\":\"equinox_get_context\"}}}},{{\"name\":\"read_file\",\"args\":{{\"Path\":\"a.ts\"}}}}]}}\n\
                 {{\"step_index\":3,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"created_at\":\"{now}\",\"status\":\"DONE\",\"content\":\"{}\"}}\n\
                 {{\"step_index\":4,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"created_at\":\"{now}\",\"status\":\"DONE\",\"content\":\"{}\"}}\n\
                 {{\"source\":\"SYSTEM\",\"type\":\"GENERIC\",\"created_at\":\"{now}\",\"status\":\"ERROR\",\"content\":\"unrelated system event without step_index\"}}\n",
                "y".repeat(800),
                "z".repeat(1200)
            ),
        )
        .unwrap();
        parse_antigravity_file_granular(&af, cutoff, &mut b).unwrap();

        let rep = b.finish(7);
        assert_eq!(rep.sessions_scanned, 2);
        // mcp__equinox__equinox_get_context called once in Claude (deduped!) + once in Antigravity = 2 calls
        let eq_mcp = rep
            .mcp_tools
            .iter()
            .find(|r| r.qualified == "equinox/equinox_get_context")
            .expect("equinox MCP tool aggregated across providers");
        assert_eq!(eq_mcp.calls, 2);
        assert_eq!(eq_mcp.errors, 0, "Orphan system GENERIC must not attribute as tool error");
        assert_eq!(eq_mcp.providers, vec!["claude".to_string(), "gemini".to_string()]);
        assert!(rep.work_types.iter().any(|w| w.kind == "review_audit"));
        assert!(rep.work_types.iter().any(|w| w.kind == "debugging"));
        assert!(!rep.top_sinks.is_empty());

        // H15-06: Codex counter reset preserves pre-reset + post-reset consumption & rejects missing/future timestamps!
        let future = (Utc::now() + Duration::hours(2)).to_rfc3339();
        let cxf = dir.join("codex_reset.jsonl");
        std::fs::write(
            &cxf,
            format!(
                "{{\"timestamp\":\"{now}\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"total_token_usage\":{{\"input_tokens\":500,\"cached_input_tokens\":100,\"output_tokens\":50}}}}}}}}\n\
                 {{\"timestamp\":\"{now}\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"total_token_usage\":{{\"input_tokens\":200,\"cached_input_tokens\":50,\"output_tokens\":25}}}}}}}}\n\
                 {{\"timestamp\":\"{future}\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"total_token_usage\":{{\"input_tokens\":99999,\"cached_input_tokens\":0,\"output_tokens\":9999}}}}}}}}\n\
                 {{\"payload\":{{\"type\":\"token_count\",\"info\":{{\"total_token_usage\":{{\"input_tokens\":88888,\"cached_input_tokens\":0,\"output_tokens\":8888}}}}}}}}\n"
            ),
        )
        .unwrap();
        let (xi, _xcw, xcr, xo, _) = parse_codex_file_usage(&cxf, cutoff).unwrap();
        // Pre-reset fresh_in=400, cr=100, out=50 + post-reset fresh_in=150, cr=50, out=25 => (550, 150, 75)
        assert_eq!((xi, xcr, xo), (550, 150, 75));

        // M27-04: Authoritative structured `is_read_only` detection from provider JSONL metadata
        // (Codex `turn_context.payload.sandbox_policy.type` and Claude `permissionMode`),
        // tracking latest turn transitions and conservatively defaulting unknown sessions to writable!
        let mtime = Utc::now();
        let active_cut = mtime - Duration::minutes(10);

        let cx_ro = dir.join("codex_ro.jsonl");
        std::fs::write(
            &cx_ro,
            "{\"type\":\"session_meta\",\"payload\":{\"session_id\":\"ro1\",\"cwd\":\"/tmp/demo\"}}\n\
             {\"type\":\"turn_context\",\"payload\":{\"sandbox_policy\":{\"type\":\"read-only\"}}}\n",
        )
        .unwrap();
        assert!(inspect_codex_session(&cx_ro, mtime, active_cut).unwrap().is_read_only);

        let cx_upgraded = dir.join("codex_upgraded.jsonl");
        std::fs::write(
            &cx_upgraded,
            "{\"type\":\"session_meta\",\"payload\":{\"session_id\":\"ro2\",\"cwd\":\"/tmp/demo\"}}\n\
             {\"type\":\"turn_context\",\"payload\":{\"sandbox_policy\":{\"type\":\"read-only\"}}}\n\
             {\"type\":\"turn_context\",\"payload\":{\"sandbox_policy\":{\"type\":\"workspace-write\"}}}\n",
        )
        .unwrap();
        assert!(
            !inspect_codex_session(&cx_upgraded, mtime, active_cut).unwrap().is_read_only,
            "M27-04: Latest turn switching from read-only to workspace-write MUST be writable!"
        );

        let cx_unknown = dir.join("codex_unknown.jsonl");
        std::fs::write(
            &cx_unknown,
            "{\"type\":\"session_meta\",\"payload\":{\"session_id\":\"ro3\",\"cwd\":\"/tmp/demo\"}}\n\
             {\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"Update read-only mode in settings\"}}\n",
        )
        .unwrap();
        assert!(
            !inspect_codex_session(&cx_unknown, mtime, active_cut).unwrap().is_read_only,
            "M27-04: Uncertain sandbox metadata MUST conservatively retain session as writable!"
        );

        let cl_plan = dir.join("claude_plan.jsonl");
        std::fs::write(
            &cl_plan,
            "{\"type\":\"user\",\"cwd\":\"/tmp/demo\",\"permissionMode\":\"plan\",\"message\":{\"role\":\"user\",\"content\":\"Audit repo\"}}\n",
        )
        .unwrap();
        assert!(inspect_claude_session(&cl_plan, mtime, active_cut).unwrap().is_read_only);

        let cl_exited = dir.join("claude_exited.jsonl");
        std::fs::write(
            &cl_exited,
            "{\"type\":\"user\",\"cwd\":\"/tmp/demo\",\"permissionMode\":\"plan\",\"message\":{\"role\":\"user\",\"content\":\"Plan read-only mode\"}}\n\
             {\"type\":\"user\",\"cwd\":\"/tmp/demo\",\"permissionMode\":\"acceptEdits\",\"message\":{\"role\":\"user\",\"content\":\"Proceed with update\"}}\n",
        )
        .unwrap();
        assert!(
            !inspect_claude_session(&cl_exited, mtime, active_cut).unwrap().is_read_only,
            "M27-04: Claude session exiting plan mode to acceptEdits MUST be writable!"
        );

        // M28-01 (1/4): Codex write-mode transition located inside >210 KB unsampled middle gap!
        let cx_gap = dir.join("codex_gap.jsonl");
        let pad_line = format!("{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"note\",\"data\":\"{}\"}}}}\n", "a".repeat(2000));
        let mut cx_gap_body = String::new();
        cx_gap_body.push_str("{\"type\":\"session_meta\",\"payload\":{\"session_id\":\"gap1\",\"cwd\":\"/tmp/demo\"}}\n");
        cx_gap_body.push_str("{\"type\":\"turn_context\",\"payload\":{\"sandbox_policy\":{\"type\":\"read-only\"}}}\n");
        for _ in 0..22 {
            cx_gap_body.push_str(&pad_line); // >44 KB pushes transition past 32 KB head window
        }
        cx_gap_body.push_str("{\"type\":\"turn_context\",\"payload\":{\"sandbox_policy\":{\"type\":\"workspace-write\"}}}\n");
        for _ in 0..95 {
            cx_gap_body.push_str(&pad_line); // >190 KB pushes transition before 160 KB tail window
        }
        std::fs::write(&cx_gap, &cx_gap_body).unwrap();
        assert!(
            !inspect_codex_session(&cx_gap, mtime, active_cut).unwrap().is_read_only,
            "M28-01: Codex workspace-write transition in middle gap MUST NOT inherit stale read-only head!"
        );

        // M28-01 (2/4): Claude acceptEdits transition located inside >210 KB unsampled middle gap!
        let cl_gap = dir.join("claude_gap.jsonl");
        let cl_pad = format!("{{\"type\":\"assistant\",\"message\":{{\"content\":\"{}\"}}}}\n", "b".repeat(2000));
        let mut cl_gap_body = String::new();
        cl_gap_body.push_str("{\"type\":\"user\",\"cwd\":\"/tmp/demo\",\"permissionMode\":\"plan\",\"message\":{\"role\":\"user\",\"content\":\"Plan\"}}\n");
        for _ in 0..22 {
            cl_gap_body.push_str(&cl_pad);
        }
        cl_gap_body.push_str("{\"type\":\"user\",\"cwd\":\"/tmp/demo\",\"permissionMode\":\"acceptEdits\",\"message\":{\"role\":\"user\",\"content\":\"Edit\"}}\n");
        for _ in 0..95 {
            cl_gap_body.push_str(&cl_pad);
        }
        std::fs::write(&cl_gap, &cl_gap_body).unwrap();
        assert!(
            !inspect_claude_session(&cl_gap, mtime, active_cut).unwrap().is_read_only,
            "M28-01: Claude acceptEdits transition in middle gap MUST NOT inherit stale plan head!"
        );

        // M28-01 (3/4): Codex newest turn_context missing sandbox_policy MUST conservatively be writable!
        let cx_incomplete = dir.join("codex_incomplete.jsonl");
        std::fs::write(
            &cx_incomplete,
            "{\"type\":\"session_meta\",\"payload\":{\"session_id\":\"inc1\",\"cwd\":\"/tmp/demo\"}}\n\
             {\"type\":\"turn_context\",\"payload\":{\"sandbox_policy\":{\"type\":\"read-only\"}}}\n\
             {\"type\":\"turn_context\",\"payload\":{}}\n",
        )
        .unwrap();
        assert!(
            !inspect_codex_session(&cx_incomplete, mtime, active_cut).unwrap().is_read_only,
            "M28-01: Incomplete newest Codex turn_context MUST NOT inherit older read-only policy!"
        );

        // M28-01 (4/4): Claude newest permissionMode: null (and corrupt trailing JSON) MUST conservatively be writable!
        let cl_null = dir.join("claude_null.jsonl");
        std::fs::write(
            &cl_null,
            "{\"type\":\"user\",\"cwd\":\"/tmp/demo\",\"permissionMode\":\"plan\",\"message\":{\"role\":\"user\",\"content\":\"Plan\"}}\n\
             {\"type\":\"user\",\"cwd\":\"/tmp/demo\",\"permissionMode\":null,\"message\":{\"role\":\"user\",\"content\":\"Next\"}}\n",
        )
        .unwrap();
        assert!(
            !inspect_claude_session(&cl_null, mtime, active_cut).unwrap().is_read_only,
            "M28-01: Claude newest permissionMode=null MUST NOT inherit older plan mode!"
        );

        let cx_corrupt_tail = dir.join("codex_corrupt_tail.jsonl");
        std::fs::write(
            &cx_corrupt_tail,
            "{\"type\":\"session_meta\",\"payload\":{\"session_id\":\"cor1\",\"cwd\":\"/tmp/demo\"}}\n\
             {\"type\":\"turn_context\",\"payload\":{\"sandbox_policy\":{\"type\":\"read-only\"}}}\n\
             {truncated_json_mid_write\n",
        )
        .unwrap();
        assert!(
            !inspect_codex_session(&cx_corrupt_tail, mtime, active_cut).unwrap().is_read_only,
            "M28-01: Malformed trailing JSON newer than read-only record MUST fail safe to writable!"
        );

        // M29-01 + L29-01: Exact 8 MiB (8,388,608) vs 8 MiB + 1 (8,388,609) boundary regressions
        // with and without terminal newlines, plus single-line oversized Claude plan record!
        const EIGHT_MIB: usize = 8 * 1024 * 1024;
        let make_sized_json = |prefix: &str, suffix: &str, exact_len: usize| -> String {
            let fill = exact_len - prefix.len() - suffix.len();
            let mut s = String::with_capacity(exact_len);
            s.push_str(prefix);
            for _ in 0..fill {
                s.push('x');
            }
            s.push_str(suffix);
            assert_eq!(s.len(), exact_len);
            s
        };
        let cx_head = "{\"type\":\"session_meta\",\"payload\":{\"session_id\":\"lim\",\"cwd\":\"/tmp/demo\"}}\n\
                       {\"type\":\"turn_context\",\"payload\":{\"sandbox_policy\":{\"type\":\"read-only\"}}}\n";

        let ev_exact = make_sized_json("{\"type\":\"event_msg\",\"payload\":{\"d\":\"", "\"}}", EIGHT_MIB);
        let cx_exact_nl = dir.join("codex_8mib_exact.jsonl");
        std::fs::write(&cx_exact_nl, format!("{cx_head}{ev_exact}\n")).unwrap();
        assert!(
            resolve_latest_read_only_mode(&cx_exact_nl, true),
            "M29-01: Event of exact 8 MiB (8,388,608 bytes) remains within safety limit"
        );

        let ev_over = make_sized_json("{\"type\":\"event_msg\",\"payload\":{\"d\":\"", "\"}}", EIGHT_MIB + 1);
        let cx_over_nl = dir.join("codex_8mib_over_nl.jsonl");
        std::fs::write(&cx_over_nl, format!("{cx_head}{ev_over}\n")).unwrap();
        assert!(
            !resolve_latest_read_only_mode(&cx_over_nl, true),
            "M29-01: Event of 8 MiB + 1 byte WITH trailing newline MUST fail closed to writable!"
        );

        let cx_over_nonl = dir.join("codex_8mib_over_nonl.jsonl");
        std::fs::write(&cx_over_nonl, format!("{cx_head}{ev_over}")).unwrap();
        assert!(
            !resolve_latest_read_only_mode(&cx_over_nonl, true),
            "M29-01: Event of 8 MiB + 1 byte WITHOUT trailing newline MUST fail closed to writable!"
        );

        let cl_over_single = make_sized_json(
            "{\"type\":\"user\",\"cwd\":\"/tmp/demo\",\"permissionMode\":\"plan\",\"message\":{\"role\":\"user\",\"content\":\"",
            "\"}}",
            EIGHT_MIB + 1,
        );
        let cl_over_path = dir.join("claude_8mib_over_single.jsonl");
        std::fs::write(&cl_over_path, &cl_over_single).unwrap();
        assert!(
            !resolve_latest_read_only_mode(&cl_over_path, false),
            "M29-01: Single 8 MiB + 1 byte Claude plan record at byte 0 MUST fail closed to writable!"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
