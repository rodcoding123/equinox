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
    pub title: String,
    pub recent_user_goal: String,
    pub last_summary: String,
    pub model: Option<String>,
    pub billable_tokens: u64,
    pub output_tokens: u64,
    pub cache_tokens: u64,
    pub last_active_at: String,
    pub is_active_now: bool,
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
    pub diff_stat: Option<String>,
}

static METRICS_CACHE: OnceLock<Mutex<HashMap<u32, (Instant, ProviderMetricsReport)>>> =
    OnceLock::new();

pub fn invalidate_metrics_cache() {
    if let Some(m) = METRICS_CACHE.get() {
        if let Ok(mut g) = m.lock() {
            g.clear();
        }
    }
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

    for line in reader.lines().flatten() {
        if !line.contains("\"output_tokens\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(ts_str) = v.get("timestamp").and_then(|x| x.as_str()) {
            if let Ok(ts) = DateTime::parse_from_rfc3339(ts_str) {
                if ts.with_timezone(&Utc) < cutoff {
                    continue;
                }
            }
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

    // Track cumulative deltas of `total_token_usage` inside the window so multi-day sessions
    // accurately count ONLY tokens consumed on or after `cutoff`!
    let mut baseline: Option<(u64, u64, u64, u64)> = None;
    let mut latest_in_window: Option<(u64, u64, u64, u64)> = None;
    let mut started_in_window = false;
    let mut first_line = true;
    let mut model: Option<String> = None;

    for line in reader.lines().flatten() {
        if first_line {
            first_line = false;
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if let Some(ts_str) = v.get("timestamp").and_then(|x| x.as_str()) {
                    if let Ok(ts) = DateTime::parse_from_rfc3339(ts_str) {
                        if ts.with_timezone(&Utc) >= cutoff {
                            started_in_window = true;
                        }
                    }
                }
            }
        }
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

        let ts_in_window = v
            .get("timestamp")
            .and_then(|x| x.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.with_timezone(&Utc) >= cutoff)
            .unwrap_or(true);

        if !ts_in_window {
            baseline = Some((fresh_in, cw, cr, out));
        } else {
            latest_in_window = Some((fresh_in, cw, cr, out));
        }
    }

    let Some((li, lcw, lcr, lo)) = latest_in_window else {
        return Ok((0, 0, 0, 0, model));
    };
    let (bi, bcw, bcr, bo) = if started_in_window {
        (0, 0, 0, 0)
    } else {
        baseline.unwrap_or((0, 0, 0, 0))
    };

    Ok((
        li.saturating_sub(bi),
        lcw.saturating_sub(bcw),
        lcr.saturating_sub(bcr),
        lo.saturating_sub(bo),
        model,
    ))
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

    for line in reader.lines().flatten() {
        if !line.contains("\"PLANNER_RESPONSE\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(ts_str) = v.get("created_at").and_then(|x| x.as_str()) {
            if let Ok(ts) = DateTime::parse_from_rfc3339(ts_str) {
                if ts.with_timezone(&Utc) < cutoff {
                    continue;
                }
            }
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
    let project = infer_project_name(repo_path.as_deref(), path.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str()));
    let title = if !first_user.is_empty() {
        first_user.clone()
    } else if !recent_user.is_empty() {
        recent_user.clone()
    } else {
        format!("Sessão Claude ({project})")
    };

    Some(LiveSession {
        id: format!("claude:{session_id}"),
        provider: "claude".into(),
        session_id,
        source_path: path.to_string_lossy().to_string(),
        project,
        repo_path,
        is_worktree: git.as_ref().map(|g| g.is_worktree).unwrap_or(false),
        git_branch: git.as_ref().and_then(|g| g.branch.clone()),
        git_head: git.as_ref().and_then(|g| g.head.clone()),
        dirty_files_count: git.as_ref().map(|g| g.dirty_files.len()).unwrap_or(0),
        dirty_files_preview: git
            .as_ref()
            .map(|g| g.dirty_files.iter().take(8).cloned().collect())
            .unwrap_or_default(),
        title,
        recent_user_goal: if recent_user.is_empty() { first_user } else { recent_user },
        last_summary,
        model,
        billable_tokens: tail_in + tail_out,
        output_tokens: tail_out,
        cache_tokens: tail_cache,
        last_active_at: mtime.to_rfc3339(),
        is_active_now: mtime >= active_cutoff,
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
    let project = infer_project_name(repo_path.as_deref(), None);
    let title = if !first_user.is_empty() {
        first_user.clone()
    } else if !recent_user.is_empty() {
        recent_user.clone()
    } else if !last_summary.is_empty() {
        compact_snippet(&last_summary, 90)
    } else {
        format!("Sessão Codex ({project})")
    };

    Some(LiveSession {
        id: format!("codex:{session_id}"),
        provider: "codex".into(),
        session_id,
        source_path: path.to_string_lossy().to_string(),
        project,
        repo_path,
        is_worktree: git.as_ref().map(|g| g.is_worktree).unwrap_or(false),
        git_branch: git.as_ref().and_then(|g| g.branch.clone()),
        git_head: git.as_ref().and_then(|g| g.head.clone()),
        dirty_files_count: git.as_ref().map(|g| g.dirty_files.len()).unwrap_or(0),
        dirty_files_preview: git
            .as_ref()
            .map(|g| g.dirty_files.iter().take(8).cloned().collect())
            .unwrap_or_default(),
        title,
        recent_user_goal: if recent_user.is_empty() { first_user } else { recent_user },
        last_summary,
        model: model.or_else(|| Some("Codex".into())),
        billable_tokens: billable,
        output_tokens: out_tok,
        cache_tokens: cache_tok,
        last_active_at: mtime.to_rfc3339(),
        is_active_now: mtime >= active_cutoff,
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
    let project = infer_project_name(repo_path.as_deref(), None);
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
        repo_path,
        is_worktree: git.as_ref().map(|g| g.is_worktree).unwrap_or(false),
        git_branch: git.as_ref().and_then(|g| g.branch.clone()),
        git_head: git.as_ref().and_then(|g| g.head.clone()),
        dirty_files_count: git.as_ref().map(|g| g.dirty_files.len()).unwrap_or(0),
        dirty_files_preview: git
            .as_ref()
            .map(|g| g.dirty_files.iter().take(8).cloned().collect())
            .unwrap_or_default(),
        title,
        recent_user_goal: if recent_user.is_empty() { first_user } else { recent_user },
        last_summary,
        model,
        billable_tokens: billable,
        output_tokens: out_tok,
        cache_tokens: cache_tok,
        last_active_at: mtime.to_rfc3339(),
        is_active_now: mtime >= active_cutoff,
    })
}

// ---------- SEAMLESS SESSION HANDOFF PACKAGER ("PASSAGEM DE BASTÃO") ----------

pub fn capture_session_handoff(
    db: &Db,
    tx: &broadcast::Sender<String>,
    req: CaptureHandoffReq,
) -> Result<SessionHandoff> {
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

    let repo_path = req
        .repo_path
        .filter(|s| !s.trim().is_empty())
        .or_else(|| discovered.as_ref().and_then(|s| s.repo_path.clone()))
        .unwrap_or_else(|| ".".into());

    let mut git = if Path::new(&repo_path).exists() {
        Some(inspect_git_snapshot(Path::new(&repo_path)))
    } else {
        None
    };

    // Optional safe WIP commit ONLY when explicitly requested by operator/caller
    let mut wip_note = String::new();
    if req.auto_wip_commit {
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
                if !g.dirty_files.is_empty() {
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
        "(nenhum arquivo sujo — trabalho limpo no HEAD)".to_string()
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

    let saved = db.insert_session_handoff(NewSessionHandoff {
        source_provider: source_provider.clone(),
        source_session_id,
        target_provider: target_provider.clone(),
        project: project.clone(),
        repo_path: repo_path.clone(),
        worktree_path,
        git_branch: git_branch.clone(),
        git_head: git_head.clone(),
        title: title.clone(),
        objective,
        completed_summary: completed.clone(),
        pending_next_steps: pending_next_steps.clone(),
        touched_files,
        git_diff_stat,
        resume_prompt,
    })?;

    // Also mirror as a concise handoff in Shared Brain so `equinox_get_context` surfaces it immediately
    let _ = db.insert_memory(NewMemory {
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
    });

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
            let files_str = if s.dirty_files_preview.is_empty() {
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
    let toplevel = run_git(dir, &["rev-parse", "--show-toplevel"]);
    let Some(root) = toplevel else {
        return GitSnapshot {
            git_root: None,
            is_worktree: false,
            branch: None,
            head: None,
            recent_commits: vec![],
            dirty_files: vec![],
            diff_stat: None,
        };
    };
    let root_path = Path::new(&root);
    let is_worktree = root_path.join(".git").is_file();
    let branch = run_git(root_path, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let head = run_git(root_path, &["rev-parse", "--short", "HEAD"]);
    let recent_commits = run_git(root_path, &["log", "-n", "4", "--oneline"])
        .map(|s| s.lines().map(String::from).collect())
        .unwrap_or_default();
    let dirty_files = run_git(root_path, &["status", "--porcelain"])
        .map(|s| {
            s.lines()
                .filter_map(|l| {
                    let trimmed = l.trim_start();
                    // `git status --porcelain` lines have 1-2 status chars followed by whitespace and path.
                    // Using `split_once(' ')` avoids slicing off the first letter when `run_git` trims leading space.
                    let (_, rest) = trimmed.split_once(char::is_whitespace)?;
                    let clean = rest.trim().trim_matches('"');
                    if clean.is_empty() { None } else { Some(clean.to_string()) }
                })
                .collect()
        })
        .unwrap_or_default();
    let diff_stat = run_git(root_path, &["diff", "--stat"]).filter(|s| !s.trim().is_empty());

    GitSnapshot {
        git_root: Some(root),
        is_worktree,
        branch,
        head,
        recent_commits,
        dirty_files,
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
        let p = Path::new(rp);
        let name = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        if name.eq_ignore_ascii_case("web") || name.eq_ignore_ascii_case("frontend") {
            if let Some(parent_name) = p.parent().and_then(|pp| pp.file_name()).and_then(|s| s.to_str()) {
                return parent_name.to_string();
            }
        }
        if !name.is_empty() && name != "." {
            return name;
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
                project: Some("ParadiseHMS".into()),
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
            resume_handoff_markdown(&db, &tx, Some(&saved.id), Some("ParadiseHMS"), "claude")
                .unwrap();
        assert_eq!(claimed.status, "claimed");
        assert_eq!(claimed.claimed_by.as_deref(), Some("claude"));
        assert!(md.contains("assumido por `claude`"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
