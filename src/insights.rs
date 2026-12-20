use crate::config::{self, EquinoxConfig};
use crate::db::{Db, InsightReportRow, WorkOrder};
use crate::llm::LocalEngineManager;
use crate::telemetry;
use crate::worker;
use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration as StdDuration, Instant};
use tokio::sync::broadcast;
use uuid::Uuid;
use walkdir::WalkDir;

static IDLE_ANALYST_RUNNING: AtomicBool = AtomicBool::new(false);

// ============================================================================
// DATA MODELS (Benchmark Observatory, Context Diet, Attention Radar, Insights)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionFacet {
    pub provider: String, // "claude" | "codex" | "gemini"
    pub session_id: String,
    pub project: String,
    pub model: Option<String>,
    pub category: String,
    pub last_active_at: String,
    pub last_active_day: String, // YYYY-MM-DD
    pub real_tasks: u64,
    pub billable_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub peak_context_tokens: u64,
    pub five_hour_tokens: u64,
    pub tool_calls: u64,
    pub tool_errors: u64,
    pub friction_loops: u64,
    pub hook_redirects: u64,
    pub quality_score: u64,
    pub obese: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderBenchmark {
    pub provider: String,
    pub label: String,
    pub top_model: Option<String>,
    pub sessions_count: u64,
    pub tasks_count: u64,
    pub billable_tokens: u64,
    pub cache_read_tokens: u64,
    pub avg_tokens_per_task: u64,
    pub cache_hit_pct: f64,
    pub tool_calls: u64,
    pub tool_errors: u64,
    pub tool_error_rate_pct: f64,
    pub friction_loops: u64,
    pub friction_rate_pct: f64,
    pub quality_score: f64,
    pub tokens_saved: u64,
    pub est_usd_saved: f64,
    pub five_hour_burn_tokens: u64,
    pub work_orders_offloaded: u64,
    pub hook_redirects: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalModelBenchmark {
    pub model: String,
    pub work_orders: u64,
    pub succeeded: u64,
    pub applied: u64,
    pub failed: u64,
    pub verify_pass_pct: f64,
    pub real_diff_pct: f64,
    pub apply_rate_pct: f64,
    pub avg_steps: f64,
    pub avg_duration_secs: f64,
    pub avg_tokens_per_task: u64,
    pub avg_tokens_per_line: u64,
    pub total_lines_changed: u64,
    pub quality_score: f64,
    pub best_category: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuadrantPoint {
    pub id: String,
    pub label: String,
    pub kind: String, // "frontier" | "local"
    pub provider: String,
    pub avg_tokens_per_task: u64,
    pub quality_score: f64,
    pub tasks_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyTrendPoint {
    pub day: String, // YYYY-MM-DD
    pub claude_tokens: u64,
    pub codex_tokens: u64,
    pub gemini_tokens: u64,
    pub saved_tokens: u64,
    pub tasks_count: u64,
    pub work_orders: u64,
    pub avg_quality: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectBenchmark {
    pub project: String,
    pub sessions: u64,
    pub tasks: u64,
    pub billable_tokens: u64,
    pub avg_tokens_per_task: u64,
    pub work_orders: u64,
    pub tokens_saved: u64,
    pub avg_quality: f64,
    pub top_provider: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CategoryBenchmark {
    pub category: String,
    pub label: String,
    pub tasks: u64,
    pub work_orders: u64,
    pub avg_tokens_per_task: u64,
    pub avg_quality: f64,
    pub local_offload_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkSummary {
    pub ecosystem_quality_score: f64,
    pub avg_tokens_per_task: u64,
    pub total_tasks: u64,
    pub total_sessions: u64,
    pub total_billable_tokens: u64,
    pub total_tokens_saved: u64,
    #[serde(default)]
    pub work_order_tokens_saved: u64,
    #[serde(default)]
    pub mcp_context_tokens_saved: u64,
    pub est_usd_saved: f64,
    pub overall_savings_pct: f64,
    pub overall_friction_pct: f64,
    pub local_work_orders: u64,
    pub local_avg_quality: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkReport {
    pub window_days: u32,
    pub category_filter: String,
    pub updated_at: String,
    pub summary: BenchmarkSummary,
    pub providers: Vec<ProviderBenchmark>,
    pub local_models: Vec<LocalModelBenchmark>,
    pub quadrant_points: Vec<QuadrantPoint>,
    pub daily_series: Vec<DailyTrendPoint>,
    pub projects: Vec<ProjectBenchmark>,
    pub categories: Vec<CategoryBenchmark>,
}

// ---------- Pillar 3: Context Diet & MCP Bloat + Burn-Rate ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderContextDiet {
    pub provider: String,
    pub label: String,
    pub mcp_count: usize,
    pub mcp_names: Vec<String>,
    pub estimated_mcp_tokens: u64,
    pub rules_file: String,
    pub rules_words: usize,
    pub rules_tokens: u64,
    pub total_turn0_tokens: u64,
    pub status: String, // "lean" | "moderate" | "bloated"
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObeseSessionAlert {
    pub provider: String,
    pub session_id: String,
    pub project: String,
    pub peak_context_tokens: u64,
    pub billable_tokens: u64,
    pub real_tasks: u64,
    pub last_active_at: String,
    pub recommendation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextDietAudit {
    pub audited_at: String,
    pub total_turn0_tax_tokens: u64,
    pub providers: Vec<ProviderContextDiet>,
    pub obese_sessions: Vec<ObeseSessionAlert>,
    pub five_hour_burn_total: u64,
    pub top_recommendation: String,
}

// ---------- Pillar 5: Parallel Agent Attention Radar ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttentionAgentItem {
    pub id: String,
    pub provider: String,
    pub project: String,
    pub repo_path: Option<String>,
    pub title: String,
    pub state: String, // "needs_attention" | "working" | "ready"
    pub state_reason: String,
    #[serde(default)]
    pub state_reason_en: String,
    pub billable_tokens: u64,
    pub obese: bool,
    pub dirty_files_count: usize,
    pub last_active_at: String,
    pub idle_seconds: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoCollisionAlert {
    pub project: String,
    pub repo_path: String,
    pub providers: Vec<String>,
    pub session_count: usize,
    /// M24-03: Strictly real dirty file paths ONLY (never warning prose!) so downstream Studio lease
    /// pickers can safely preselect every entry without polluting `literal_files`.
    pub dirty_files_preview: Vec<String>,
    /// M24-03: True when Git status discovery failed in 1+ participating session.
    #[serde(default)]
    pub git_status_unavailable: bool,
    /// M24-03: True when active coordination (mission, messages, or leases) was recorded for this repo.
    #[serde(default)]
    pub coordination_recorded: bool,
    /// L25-02: True when active file lease(s) exist on this repo but do not cover all dirty files.
    #[serde(default)]
    pub partial_lease_coverage: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttentionRadar {
    pub updated_at: String,
    pub needs_attention_count: usize,
    pub working_count: usize,
    pub ready_count: usize,
    pub active_work_orders: usize,
    pub collisions: Vec<RepoCollisionAlert>,
    #[serde(default)]
    pub coordinated_repos: Vec<String>,
    pub agents: Vec<AttentionAgentItem>,
}

// ---------- Pillar 2: Editorial Insights Report ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InsightStrength {
    pub title: String,
    pub detail: String,
    pub metric: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InsightFriction {
    pub severity: String, // "high" | "medium" | "low"
    pub title: String,
    pub detail: String,
    pub affected_provider: String,
    pub fix: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InsightRuleSuggestion {
    pub title: String,
    pub scope: String,
    pub rule_text: String,
    pub rationale: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InsightCodeTip {
    pub project: String,
    pub title: String,
    pub detail: String,
    pub impact: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InsightHorizon {
    pub title: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InsightsNarrative {
    pub headline: String,
    pub at_a_glance: Vec<String>,
    pub whats_working: Vec<InsightStrength>,
    pub friction_patterns: Vec<InsightFriction>,
    pub rule_suggestions: Vec<InsightRuleSuggestion>,
    pub code_and_flow_tips: Vec<InsightCodeTip>,
    pub on_the_horizon: Vec<InsightHorizon>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FullInsightReport {
    pub id: String,
    pub window_days: u32,
    pub generated_by_model: String,
    pub trigger_source: String,
    pub created_at: String,
    pub html_path: Option<String>,
    pub benchmark: BenchmarkReport,
    pub context_diet: ContextDietAudit,
    pub narrative: InsightsNarrative,
}

// ============================================================================
// 1. REAL-REPO BENCHMARK & GRANULAR SESSION FACETS ENGINE
// ============================================================================

pub fn compute_benchmark_report(
    db: &Db,
    window_days: u32,
    category_filter: Option<&str>,
) -> BenchmarkReport {
    let days = window_days.clamp(1, 90);
    let cat_filter = category_filter
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty() && s != "all" && s != "todas")
        .unwrap_or_else(|| "all".to_string());

    let now = Utc::now();
    let cutoff = now - Duration::days(days as i64);
    let cutoff_iso = cutoff.to_rfc3339();
    let five_hours_ago = now - Duration::hours(5);

    let all_facets = collect_session_facets(db, cutoff, five_hours_ago);
    let facets: Vec<SessionFacet> = if cat_filter == "all" {
        all_facets.clone()
    } else {
        all_facets
            .iter()
            .filter(|f| f.category == cat_filter)
            .cloned()
            .collect()
    };

    let all_wos = db.list_work_orders_since(&cutoff_iso, 50_000).unwrap_or_default();
    let wos: Vec<WorkOrder> = if cat_filter == "all" {
        all_wos.clone()
    } else {
        all_wos
            .iter()
            .filter(|w| w.task_category == cat_filter)
            .cloned()
            .collect()
    };

    // Apply IDENTICAL category filter to numerator & denominator so filtered views never mix unfiltered savings!
    let mut savings_by_provider: HashMap<String, (u64, u64)> = HashMap::new();
    if cat_filter == "all" {
        let savings_rows = db.provider_savings_since(&cutoff_iso).unwrap_or_default();
        for r in savings_rows {
            let entry = savings_by_provider.entry(r.provider).or_insert((0, 0));
            entry.0 += r.tokens_saved.max(0) as u64;
            entry.1 += r.work_orders_offloaded.max(0) as u64;
        }
    } else {
        for w in &wos {
            let realized = crate::db::realized_work_order_tokens_saved(
                &w.status,
                w.verify_passed,
                w.frontier_tokens_saved,
            );
            if realized > 0 {
                let low = w.requested_by.trim().to_ascii_lowercase();
                let pid = if low.contains("claude") {
                    "claude"
                } else if low.contains("codex") || low.contains("openai") {
                    "codex"
                } else if low.contains("gemini") || low.contains("antigravity") {
                    "gemini"
                } else {
                    "local"
                };
                let entry = savings_by_provider.entry(pid.to_string()).or_insert((0, 0));
                entry.0 += realized as u64;
                entry.1 += 1;
            }
        }
    }

    // Aggregate per Frontier Provider using the SINGLE canonical pricing policy (`economics::blended_provider_usd_per_mtok`)
    let mut providers = Vec::new();
    for (pid, label) in [
        ("claude", "Claude"),
        ("codex", "Codex"),
        ("gemini", "Antigravity / Gemini"),
    ] {
        let usd_per_m_billable = crate::economics::blended_provider_usd_per_mtok(pid);
        let pf: Vec<&SessionFacet> = facets.iter().filter(|f| f.provider == pid).collect();
        let sessions_count = pf.len() as u64;
        let tasks_count: u64 = pf.iter().map(|f| f.real_tasks.max(1)).sum();
        let billable_tokens: u64 = pf.iter().map(|f| f.billable_tokens).sum();
        let cache_read_tokens: u64 = pf.iter().map(|f| f.cache_read_tokens).sum();
        let tool_calls: u64 = pf.iter().map(|f| f.tool_calls).sum();
        let tool_errors: u64 = pf.iter().map(|f| f.tool_errors).sum();
        let friction_loops: u64 = pf.iter().map(|f| f.friction_loops).sum();
        let five_hour_burn_tokens: u64 = pf.iter().map(|f| f.five_hour_tokens).sum();
        let hook_redirects: u64 = pf.iter().map(|f| f.hook_redirects).sum();

        let avg_tokens_per_task = if tasks_count > 0 {
            billable_tokens / tasks_count
        } else {
            0
        };
        let total_in_all = billable_tokens + cache_read_tokens;
        let cache_hit_pct = if total_in_all > 0 {
            round1((cache_read_tokens as f64 / total_in_all as f64) * 100.0)
        } else {
            0.0
        };
        let tool_error_rate_pct = if tool_calls > 0 {
            round1((tool_errors as f64 / tool_calls as f64) * 100.0)
        } else {
            0.0
        };
        let friction_rate_pct = if tasks_count > 0 {
            round1(((friction_loops as f64 / tasks_count as f64) * 100.0).min(100.0))
        } else {
            0.0
        };
        let quality_score = if sessions_count > 0 {
            let weighted_sum: f64 = pf
                .iter()
                .map(|f| f.quality_score as f64 * (f.real_tasks.max(1) as f64))
                .sum();
            round1(weighted_sum / tasks_count.max(1) as f64)
        } else {
            0.0
        };

        let mut model_counts: HashMap<String, u64> = HashMap::new();
        for f in &pf {
            if let Some(ref m) = f.model {
                *model_counts.entry(m.clone()).or_default() += 1;
            }
        }
        let top_model = model_counts
            .into_iter()
            .max_by_key(|(_, c)| *c)
            .map(|(m, _)| m);

        let (tokens_saved, work_orders_offloaded) = savings_by_provider
            .get(pid)
            .copied()
            .unwrap_or((0, 0));
        let est_usd_saved = round2((tokens_saved as f64 / 1_000_000.0) * usd_per_m_billable);

        providers.push(ProviderBenchmark {
            provider: pid.into(),
            label: label.into(),
            top_model,
            sessions_count,
            tasks_count,
            billable_tokens,
            cache_read_tokens,
            avg_tokens_per_task,
            cache_hit_pct,
            tool_calls,
            tool_errors,
            tool_error_rate_pct,
            friction_loops,
            friction_rate_pct,
            quality_score,
            tokens_saved,
            est_usd_saved,
            five_hour_burn_tokens,
            work_orders_offloaded,
            hook_redirects,
        });
    }

    // Aggregate per Local Model Leaderboard
    let mut by_local_model: HashMap<String, Vec<&WorkOrder>> = HashMap::new();
    for w in &wos {
        if w.status == "running" || w.status == "queued" {
            continue;
        }
        let model_name = if !w.local_model.trim().is_empty() {
            w.local_model.clone()
        } else if w.assigned_engine != "local" {
            w.assigned_engine.clone()
        } else {
            "IA Local (legado)".to_string()
        };
        by_local_model.entry(model_name).or_default().push(w);
    }

    let mut local_models: Vec<LocalModelBenchmark> = by_local_model
        .into_iter()
        .map(|(model, list)| {
            let n = list.len() as u64;
            let succeeded = list.iter().filter(|w| w.status == "succeeded").count() as u64;
            let applied = list.iter().filter(|w| w.status == "applied").count() as u64;
            let failed = list.iter().filter(|w| w.status == "failed").count() as u64;
            let verified_total = list.iter().filter(|w| w.verify_passed.is_some()).count() as u64;
            let verified_ok = list.iter().filter(|w| w.verify_passed == Some(true)).count() as u64;
            let real_diffs = list
                .iter()
                .filter(|w| (w.diff_lines_added + w.diff_lines_removed) > 0)
                .count() as u64;
            let total_steps: i64 = list.iter().map(|w| w.steps_taken).sum();
            let total_dur_ms: i64 = list.iter().map(|w| w.duration_ms).sum();
            let total_local_tok: i64 = list
                .iter()
                .map(|w| w.local_tokens_in + w.local_tokens_out)
                .sum();
            let total_lines: i64 = list
                .iter()
                .map(|w| w.diff_lines_added + w.diff_lines_removed)
                .sum();
            let avg_quality = if n > 0 {
                let sum_q: i64 = list
                    .iter()
                    .map(|w| {
                        if w.quality_score > 0 {
                            w.quality_score
                        } else {
                            worker::compute_work_order_quality_score(
                                &w.status,
                                w.verify_passed,
                                w.diff_lines_added + w.diff_lines_removed,
                                w.steps_taken,
                                w.max_steps,
                                w.tool_errors,
                                !w.files_hint.is_empty(),
                            )
                        }
                    })
                    .sum();
                round1(sum_q as f64 / n as f64)
            } else {
                0.0
            };

            let mut cat_scores: HashMap<String, (i64, u64)> = HashMap::new();
            for w in &list {
                let e = cat_scores.entry(w.task_category.clone()).or_insert((0, 0));
                e.0 += w.quality_score;
                e.1 += 1;
            }
            let best_category = cat_scores
                .into_iter()
                .max_by_key(|(_, (s, c))| if *c > 0 { *s / (*c as i64) } else { 0 })
                .map(|(cat, _)| category_label_pt(&cat).to_string())
                .unwrap_or_else(|| "Geral".into());

            LocalModelBenchmark {
                model,
                work_orders: n,
                succeeded,
                applied,
                failed,
                verify_pass_pct: if verified_total > 0 {
                    round1((verified_ok as f64 / verified_total as f64) * 100.0)
                } else {
                    round1(((succeeded + applied) as f64 / n.max(1) as f64) * 100.0)
                },
                real_diff_pct: round1((real_diffs as f64 / n.max(1) as f64) * 100.0),
                apply_rate_pct: round1(((succeeded + applied) as f64 / n.max(1) as f64) * 100.0),
                avg_steps: round1(total_steps as f64 / n.max(1) as f64),
                avg_duration_secs: round1((total_dur_ms as f64 / 1000.0) / n.max(1) as f64),
                avg_tokens_per_task: (total_local_tok.max(0) as u64) / n.max(1),
                avg_tokens_per_line: if total_lines > 0 {
                    (total_local_tok.max(0) as u64) / (total_lines as u64)
                } else {
                    0
                },
                total_lines_changed: total_lines.max(0) as u64,
                quality_score: avg_quality,
                best_category,
            }
        })
        .collect();
    local_models.sort_by(|a, b| {
        b.quality_score
            .partial_cmp(&a.quality_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.work_orders.cmp(&a.work_orders))
    });

    // Quadrant Scatter Points (Quality 0..100 vs Avg Tokens/Task)
    let mut quadrant_points = Vec::new();
    for p in &providers {
        if p.tasks_count > 0 {
            quadrant_points.push(QuadrantPoint {
                id: p.provider.clone(),
                label: p.label.clone(),
                kind: "frontier".into(),
                provider: p.provider.clone(),
                avg_tokens_per_task: p.avg_tokens_per_task,
                quality_score: p.quality_score,
                tasks_count: p.tasks_count,
            });
        }
    }
    for lm in &local_models {
        if lm.work_orders > 0 {
            quadrant_points.push(QuadrantPoint {
                id: format!("local:{}", lm.model),
                label: short_model_label(&lm.model),
                kind: "local".into(),
                provider: "local".into(),
                avg_tokens_per_task: lm.avg_tokens_per_task,
                quality_score: lm.quality_score,
                tasks_count: lm.work_orders,
            });
        }
    }

    // Daily Trend Series: cover EVERY UTC calendar day from `cutoff.date_naive()` through `now.date_naive()`
    // (full 1..=90d support, zero boundary truncation on rolling windows like `days=2`!).
    let mut day_map: BTreeMap<String, (u64, u64, u64, u64, u64, u64, f64, u64)> = BTreeMap::new();
    let mut cur_day = cutoff.date_naive();
    let end_day = now.date_naive();
    while cur_day <= end_day {
        day_map.insert(cur_day.format("%Y-%m-%d").to_string(), (0, 0, 0, 0, 0, 0, 0.0, 0));
        cur_day += Duration::days(1);
    }
    for f in &facets {
        if let Some(e) = day_map.get_mut(&f.last_active_day) {
            match f.provider.as_str() {
                "claude" => e.0 += f.billable_tokens,
                "codex" => e.1 += f.billable_tokens,
                "gemini" => e.2 += f.billable_tokens,
                _ => {}
            }
            e.4 += f.real_tasks.max(1);
            e.6 += f.quality_score as f64;
            e.7 += 1;
        }
    }
    let mut work_order_tokens_saved: u64 = 0;
    for w in &wos {
        let day_key = chrono::DateTime::parse_from_rfc3339(&w.created_at)
            .map(|dt| dt.with_timezone(&Utc).format("%Y-%m-%d").to_string())
            .unwrap_or_else(|_| w.created_at.chars().take(10).collect());
        let realized = crate::db::realized_work_order_tokens_saved(
            &w.status,
            w.verify_passed,
            w.frontier_tokens_saved,
        ) as u64;
        work_order_tokens_saved += realized;
        if let Some(e) = day_map.get_mut(&day_key) {
            e.3 += realized;
            e.5 += 1;
        }
    }
    let daily_series: Vec<DailyTrendPoint> = day_map
        .into_iter()
        .map(|(day, (c, o, g, s, t, wo_c, q_sum, q_n))| DailyTrendPoint {
            day,
            claude_tokens: c,
            codex_tokens: o,
            gemini_tokens: g,
            saved_tokens: s,
            tasks_count: t,
            work_orders: wo_c,
            avg_quality: if q_n > 0 { round1(q_sum / q_n as f64) } else { 0.0 },
        })
        .collect();

    // Project Hotspots (case-insensitive bucketing so "Equinox" and "equinox" never split!)
    let norm_proj = |raw: &str, rp: Option<&str>| -> String {
        let tr = raw.trim();
        if tr.eq_ignore_ascii_case("web") {
            return "Equinox".to_string();
        }
        let cleaned = crate::config::human_project_name(tr, rp);
        let t = cleaned.trim();
        if t.is_empty()
            || t.eq_ignore_ascii_case("geral")
            || t.eq_ignore_ascii_case("sessões gerais")
            || t.eq_ignore_ascii_case("sessoes gerais")
            || !t.chars().any(|c| c.is_alphanumeric())
        {
            "Sessões gerais".to_string()
        } else if t.eq_ignore_ascii_case("web") {
            "Equinox".to_string()
        } else {
            t.to_string()
        }
    };
    let mut proj_map: HashMap<String, (String, u64, u64, u64, u64, u64, f64, u64, HashMap<String, u64>)> =
        HashMap::new();
    for f in &facets {
        let proj = norm_proj(&f.project, None);
        let key = proj.to_lowercase();
        let e = proj_map
            .entry(key)
            .or_insert_with(|| (proj.clone(), 0, 0, 0, 0, 0, 0.0, 0, HashMap::new()));
        if !e.0.chars().any(|c| c.is_uppercase()) && proj.chars().any(|c| c.is_uppercase()) {
            e.0 = proj;
        }
        e.1 += 1;
        e.2 += f.real_tasks.max(1);
        e.3 += f.billable_tokens;
        e.6 += f.quality_score as f64;
        e.7 += 1;
        *e.8.entry(f.provider.clone()).or_default() += f.real_tasks.max(1);
    }
    for w in &wos {
        let proj = norm_proj("", Some(&w.repo_path));
        let key = proj.to_lowercase();
        let e = proj_map
            .entry(key)
            .or_insert_with(|| (proj.clone(), 0, 0, 0, 0, 0, 0.0, 0, HashMap::new()));
        if !e.0.chars().any(|c| c.is_uppercase()) && proj.chars().any(|c| c.is_uppercase()) {
            e.0 = proj;
        }
        e.4 += 1;
        e.5 += crate::db::realized_work_order_tokens_saved(
            &w.status,
            w.verify_passed,
            w.frontier_tokens_saved,
        ) as u64;
    }
    let mut projects: Vec<ProjectBenchmark> = proj_map
        .into_iter()
        .map(|(_key, (project, sess, tasks, bill, wo_c, saved, q_sum, q_n, prov_c))| {
            let top_provider = prov_c
                .into_iter()
                .max_by_key(|(_, c)| *c)
                .map(|(p, _)| p)
                .unwrap_or_else(|| "local".into());
            ProjectBenchmark {
                project,
                sessions: sess,
                tasks,
                billable_tokens: bill,
                avg_tokens_per_task: if tasks > 0 { bill / tasks } else { 0 },
                work_orders: wo_c,
                tokens_saved: saved,
                avg_quality: if q_n > 0 { round1(q_sum / q_n as f64) } else { 0.0 },
                top_provider,
            }
        })
        .collect();
    projects.sort_by(|a, b| b.billable_tokens.cmp(&a.billable_tokens).then_with(|| b.work_orders.cmp(&a.work_orders)));
    projects.truncate(8);

    // Category Breakdown (always computed over all_facets / all_wos so filter chips show real counts)
    let mut categories = Vec::new();
    for cat in ["feature", "tests", "refactor", "bugfix", "script", "docs", "other"] {
        let cf: Vec<&SessionFacet> = all_facets.iter().filter(|f| f.category == cat).collect();
        let cw: Vec<&WorkOrder> = all_wos.iter().filter(|w| w.task_category == cat).collect();
        let t_cnt: u64 = cf.iter().map(|f| f.real_tasks.max(1)).sum();
        let wo_cnt = cw.len() as u64;
        if t_cnt == 0 && wo_cnt == 0 {
            continue;
        }
        let bill: u64 = cf.iter().map(|f| f.billable_tokens).sum();
        let q_sum: f64 = cf.iter().map(|f| f.quality_score as f64).sum::<f64>()
            + cw.iter().map(|w| w.quality_score as f64).sum::<f64>();
        let q_n = (cf.len() + cw.len()) as f64;
        let denom = t_cnt + wo_cnt;
        categories.push(CategoryBenchmark {
            category: cat.into(),
            label: category_label_pt(cat).into(),
            tasks: t_cnt,
            work_orders: wo_cnt,
            avg_tokens_per_task: if t_cnt > 0 { bill / t_cnt } else { 0 },
            avg_quality: if q_n > 0.0 { round1(q_sum / q_n) } else { 0.0 },
            local_offload_pct: if denom > 0 {
                round1((wo_cnt as f64 / denom as f64) * 100.0)
            } else {
                0.0
            },
        });
    }
    categories.sort_by(|a, b| (b.tasks + b.work_orders).cmp(&(a.tasks + a.work_orders)));

    // Ecosystem Summary
    let total_tasks: u64 = providers.iter().map(|p| p.tasks_count).sum();
    let total_sessions: u64 = providers.iter().map(|p| p.sessions_count).sum();
    let total_billable: u64 = providers.iter().map(|p| p.billable_tokens).sum();
    let total_saved: u64 = providers.iter().map(|p| p.tokens_saved).sum::<u64>()
        + savings_by_provider.get("local").map(|x| x.0).unwrap_or(0);
    let mcp_context_tokens_saved: u64 = total_saved.saturating_sub(work_order_tokens_saved);
    let est_usd_saved: f64 = round2(providers.iter().map(|p| p.est_usd_saved).sum());
    let total_friction: u64 = providers.iter().map(|p| p.friction_loops).sum();
    let denom = total_billable + total_saved;
    let overall_savings_pct = if denom > 0 {
        round1((total_saved as f64 / denom as f64) * 100.0)
    } else {
        0.0
    };
    let ecosystem_quality_score = if total_tasks > 0 {
        let weighted: f64 = providers
            .iter()
            .map(|p| p.quality_score * (p.tasks_count as f64))
            .sum();
        round1(weighted / total_tasks as f64)
    } else {
        0.0
    };
    let local_wo_total: u64 = local_models.iter().map(|m| m.work_orders).sum();
    let local_avg_quality = if local_wo_total > 0 {
        let wsum: f64 = local_models
            .iter()
            .map(|m| m.quality_score * (m.work_orders as f64))
            .sum();
        round1(wsum / local_wo_total as f64)
    } else {
        0.0
    };

    BenchmarkReport {
        window_days: days,
        category_filter: cat_filter,
        updated_at: now.to_rfc3339(),
        summary: BenchmarkSummary {
            ecosystem_quality_score,
            avg_tokens_per_task: if total_tasks > 0 {
                total_billable / total_tasks
            } else {
                0
            },
            total_tasks,
            total_sessions,
            total_billable_tokens: total_billable,
            total_tokens_saved: total_saved,
            work_order_tokens_saved,
            mcp_context_tokens_saved,
            est_usd_saved,
            overall_savings_pct,
            overall_friction_pct: if total_tasks > 0 {
                round1(((total_friction as f64 / total_tasks as f64) * 100.0).min(100.0))
            } else {
                0.0
            },
            local_work_orders: local_wo_total,
            local_avg_quality,
        },
        providers,
        local_models,
        quadrant_points,
        daily_series,
        projects,
        categories,
    }
}

/// Level-1 per-file RAM cache: `(provider:sid) -> (mtime_secs, SessionFacet)` so even hot active
/// sessions (<6h) NEVER re-parse multi-MB JSONL files unless their file mtime actually changed!
fn file_facet_ram_cache() -> &'static Mutex<HashMap<String, (i64, SessionFacet)>> {
    static C: OnceLock<Mutex<HashMap<String, (i64, SessionFacet)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Level-2 unified 30-day facet snapshot cache (30s TTL): `/api/benchmarks`, `/api/kaizen`,
/// `/api/economics`, `/api/context-diet`, `/api/quota-radar` and `/api/agora` ALL share ONE scan!
fn snapshot_facets_ram_cache() -> &'static Mutex<Option<(Instant, DateTime<Utc>, Vec<SessionFacet>)>>
{
    static C: OnceLock<Mutex<Option<(Instant, DateTime<Utc>, Vec<SessionFacet>)>>> =
        OnceLock::new();
    C.get_or_init(|| Mutex::new(None))
}

pub(crate) fn collect_session_facets(
    db: &Db,
    cutoff: DateTime<Utc>,
    five_hours_ago: DateTime<Utc>,
) -> Vec<SessionFacet> {
    // Fast path: reuse unified 30d RAM snapshot if fresh (<30s) and covers `cutoff`
    if let Ok(g) = snapshot_facets_ram_cache().lock() {
        if let Some((ts, snap_cutoff, ref facets)) = *g {
            if ts.elapsed() < StdDuration::from_secs(30) && snap_cutoff <= cutoff + Duration::minutes(5) {
                let cutoff_iso = cutoff.to_rfc3339();
                return facets
                    .iter()
                    .filter(|f| f.last_active_at >= cutoff_iso)
                    .cloned()
                    .collect();
            }
        }
    }

    // Always scan at least 31 days on cache miss so subsequent 7d / 14d / 30d calls hit RAM in <1ms!
    let effective_cutoff = cutoff.min(Utc::now() - Duration::days(31));
    let all = collect_session_facets_uncached(db, effective_cutoff, five_hours_ago);

    if let Ok(mut g) = snapshot_facets_ram_cache().lock() {
        *g = Some((Instant::now(), effective_cutoff, all.clone()));
    }

    let cutoff_iso = cutoff.to_rfc3339();
    all.into_iter()
        .filter(|f| f.last_active_at >= cutoff_iso)
        .collect()
}

fn collect_session_facets_uncached(
    db: &Db,
    cutoff: DateTime<Utc>,
    five_hours_ago: DateTime<Utc>,
) -> Vec<SessionFacet> {
    let mut out = Vec::new();
    let Some(home) = dirs::home_dir() else {
        return out;
    };

    // 1. Claude Code sessions (~/.claude/projects/**/*.jsonl)
    let claude_root = home.join(".claude").join("projects");
    if claude_root.is_dir() {
        for entry in WalkDir::new(&claude_root).max_depth(3).into_iter().flatten() {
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
            let sid = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("claude")
                .to_string();
            let mtime_secs = mtime.timestamp();
            let ram_key = format!("claude:{sid}");
            if let Ok(g) = file_facet_ram_cache().lock() {
                if let Some((cached_mt, f)) = g.get(&ram_key) {
                    if *cached_mt == mtime_secs {
                        out.push(f.clone());
                        continue;
                    }
                }
            }
            // Only reuse SQLite cache when session hasn't moved into/out of 5h window (older than 6h)
            let can_cache = mtime < Utc::now() - Duration::hours(6);
            if can_cache {
                if let Ok(Some(raw)) = db.get_cached_session_facet("claude", &sid, mtime_secs) {
                    if let Ok(facet) = serde_json::from_str::<SessionFacet>(&raw) {
                        if let Ok(mut g) = file_facet_ram_cache().lock() {
                            g.insert(ram_key, (mtime_secs, facet.clone()));
                        }
                        out.push(facet);
                        continue;
                    }
                }
            }
            if let Ok(Some(facet)) = parse_claude_facet(path, &sid, mtime, cutoff, five_hours_ago) {
                if can_cache {
                    if let Ok(j) = serde_json::to_string(&facet) {
                        let _ = db.upsert_cached_session_facet("claude", &sid, mtime_secs, &j);
                    }
                }
                if let Ok(mut g) = file_facet_ram_cache().lock() {
                    g.insert(ram_key, (mtime_secs, facet.clone()));
                }
                out.push(facet);
            }
        }
    }

    // 2. Codex sessions (~/.codex/sessions/**/*.jsonl)
    let codex_root = home.join(".codex").join("sessions");
    if codex_root.is_dir() {
        for entry in WalkDir::new(&codex_root).max_depth(5).into_iter().flatten() {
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
            let sid = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("codex")
                .to_string();
            let mtime_secs = mtime.timestamp();
            let ram_key = format!("codex:{sid}");
            if let Ok(g) = file_facet_ram_cache().lock() {
                if let Some((cached_mt, f)) = g.get(&ram_key) {
                    if *cached_mt == mtime_secs {
                        out.push(f.clone());
                        continue;
                    }
                }
            }
            let can_cache = mtime < Utc::now() - Duration::hours(6);
            if can_cache {
                if let Ok(Some(raw)) = db.get_cached_session_facet("codex", &sid, mtime_secs) {
                    if let Ok(facet) = serde_json::from_str::<SessionFacet>(&raw) {
                        if let Ok(mut g) = file_facet_ram_cache().lock() {
                            g.insert(ram_key, (mtime_secs, facet.clone()));
                        }
                        out.push(facet);
                        continue;
                    }
                }
            }
            if let Ok(Some(facet)) = parse_codex_facet(path, &sid, mtime, cutoff, five_hours_ago) {
                if can_cache {
                    if let Ok(j) = serde_json::to_string(&facet) {
                        let _ = db.upsert_cached_session_facet("codex", &sid, mtime_secs, &j);
                    }
                }
                if let Ok(mut g) = file_facet_ram_cache().lock() {
                    g.insert(ram_key, (mtime_secs, facet.clone()));
                }
                out.push(facet);
            }
        }
    }

    // 3. Antigravity / Gemini sessions (~/.gemini/antigravity/brain/<id>/.system_generated/logs/transcript.jsonl)
    let gemini_root = home.join(".gemini").join("antigravity").join("brain");
    if gemini_root.is_dir() {
        if let Ok(rd) = std::fs::read_dir(&gemini_root) {
            for entry in rd.flatten() {
                let path = entry
                    .path()
                    .join(".system_generated")
                    .join("logs")
                    .join("transcript.jsonl");
                if !path.is_file() {
                    continue;
                }
                let Some(mtime) = file_mtime_utc(&path) else {
                    continue;
                };
                if mtime < cutoff {
                    continue;
                }
                let sid = entry.file_name().to_string_lossy().to_string();
                let mtime_secs = mtime.timestamp();
                let ram_key = format!("gemini:{sid}");
                if let Ok(g) = file_facet_ram_cache().lock() {
                    if let Some((cached_mt, f)) = g.get(&ram_key) {
                        if *cached_mt == mtime_secs {
                            out.push(f.clone());
                            continue;
                        }
                    }
                }
                let can_cache = mtime < Utc::now() - Duration::hours(6);
                if can_cache {
                    if let Ok(Some(raw)) = db.get_cached_session_facet("gemini", &sid, mtime_secs) {
                        if let Ok(facet) = serde_json::from_str::<SessionFacet>(&raw) {
                            if let Ok(mut g) = file_facet_ram_cache().lock() {
                                g.insert(ram_key, (mtime_secs, facet.clone()));
                            }
                            out.push(facet);
                            continue;
                        }
                    }
                }
                if let Ok(Some(facet)) =
                    parse_gemini_facet(&path, &sid, mtime, cutoff, five_hours_ago)
                {
                    if can_cache {
                        if let Ok(j) = serde_json::to_string(&facet) {
                            let _ = db.upsert_cached_session_facet("gemini", &sid, mtime_secs, &j);
                        }
                    }
                    if let Ok(mut g) = file_facet_ram_cache().lock() {
                        g.insert(ram_key, (mtime_secs, facet.clone()));
                    }
                    out.push(facet);
                }
            }
        }
    }

    for f in &mut out {
        let cleaned = f
            .project
            .trim()
            .trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | ',' | '.' | ':' | ' '));
        if !cleaned.is_empty() {
            f.project = cleaned.to_string();
        }
    }
    out
}

fn parse_claude_facet(
    path: &Path,
    sid: &str,
    mtime: DateTime<Utc>,
    cutoff: DateTime<Utc>,
    five_hours_ago: DateTime<Utc>,
) -> Result<Option<SessionFacet>> {
    let file = File::open(path)?;
    let reader = BufReader::with_capacity(64 * 1024, file);
    let mut by_msg: HashMap<String, (u64, u64, u64, u64, bool)> = HashMap::new();
    let mut anon = 0u64;
    let mut real_tasks = 0u64;
    let mut tool_calls = 0u64;
    let mut tool_errors = 0u64;
    let mut consec_errors = 0u64;
    let mut friction_loops = 0u64;
    let mut peak_ctx = 0u64;
    let mut used_equinox = false;
    let mut model: Option<String> = None;
    let mut sample_goal = String::new();
    let mut cwd_hint: Option<String> = None;

    for line in reader.lines().flatten() {
        let is_user_line = line.contains("\"type\":\"user\"");
        let has_usage = line.contains("\"output_tokens\"");
        let has_tool = line.contains("\"tool_use\"") || line.contains("\"is_error\":true");
        if line.contains("equinox_") {
            used_equinox = true;
        }
        if !is_user_line && !has_usage && !has_tool {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let ts = v
            .get("timestamp")
            .and_then(|x| x.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.with_timezone(&Utc));
        if let Some(t) = ts {
            if t < cutoff {
                continue;
            }
        }
        let in_5h = ts.map(|t| t >= five_hours_ago).unwrap_or(mtime >= five_hours_ago);

        if cwd_hint.is_none() {
            if let Some(c) = v.get("cwd").and_then(|x| x.as_str()) {
                if !c.is_empty() {
                    cwd_hint = Some(c.to_string());
                }
            }
        }

        if is_user_line {
            let content = v.pointer("/message/content");
            let is_tool_res = content
                .and_then(|c| c.as_array())
                .map(|arr| {
                    arr.iter()
                        .any(|item| item.get("type").and_then(|t| t.as_str()) == Some("tool_result"))
                })
                .unwrap_or(false);
            if is_tool_res {
                let had_err = content
                    .and_then(|c| c.as_array())
                    .map(|arr| {
                        arr.iter()
                            .any(|i| i.get("is_error").and_then(|b| b.as_bool()) == Some(true))
                    })
                    .unwrap_or(false);
                if had_err {
                    tool_errors += 1;
                    consec_errors += 1;
                    if consec_errors == 3 {
                        friction_loops += 1;
                    }
                } else {
                    consec_errors = 0;
                }
            } else {
                let text = extract_text_preview(content);
                if text.trim().len() >= 10 {
                    real_tasks += 1;
                    if sample_goal.is_empty() {
                        sample_goal = text.chars().take(240).collect();
                    }
                }
            }
        }

        if let Some(arr) = v.pointer("/message/content").and_then(|c| c.as_array()) {
            for item in arr {
                if item.get("type").and_then(|t| t.as_str()) == Some("tool_use") {
                    tool_calls += 1;
                }
            }
        }

        if has_usage {
            let msg = v.get("message").unwrap_or(&v);
            if let Some(usage) = msg.get("usage") {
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
                let ctx_now = inp + cw + cr;
                if ctx_now > peak_ctx {
                    peak_ctx = ctx_now;
                }
                if let Some(m) = msg.get("model").and_then(|x| x.as_str()) {
                    if !m.is_empty() && !m.starts_with('<') {
                        model = Some(m.to_string());
                    }
                }
                let key = msg
                    .get("id")
                    .and_then(|x| x.as_str())
                    .map(String::from)
                    .unwrap_or_else(|| {
                        anon += 1;
                        format!("a_{anon}")
                    });
                let entry = by_msg.entry(key).or_insert((0, 0, 0, 0, in_5h));
                if out >= entry.3 {
                    *entry = (inp, cw, cr, out, in_5h || entry.4);
                }
            }
        }
    }

    let (mut billable, mut cache_read, mut output, mut five_h) = (0u64, 0u64, 0u64, 0u64);
    for (i, cw, cr, o, is_5h) in by_msg.into_values() {
        let b = i + cw + o;
        billable += b;
        cache_read += cr;
        output += o;
        if is_5h {
            five_h += b;
        }
    }
    if billable + cache_read == 0 {
        return Ok(None);
    }

    let project = cwd_hint
        .as_deref()
        .and_then(|c| Path::new(c).file_name().and_then(|s| s.to_str()))
        .or_else(|| {
            path.parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .map(|slug| slug.rsplit('-').next().unwrap_or(slug))
        })
        .unwrap_or("Claude")
        .to_string();

    let tasks = real_tasks.max(1);
    let quality = compute_frontier_quality_score(
        billable,
        cache_read,
        tasks,
        tool_calls,
        tool_errors,
        friction_loops,
        used_equinox,
    );
    let obese = peak_ctx >= 120_000 || billable >= 2_500_000;

    Ok(Some(SessionFacet {
        provider: "claude".into(),
        session_id: sid.to_string(),
        project,
        model,
        category: worker::classify_task_category(&sample_goal, "", &[]).into(),
        last_active_at: mtime.to_rfc3339(),
        last_active_day: mtime.format("%Y-%m-%d").to_string(),
        real_tasks: tasks,
        billable_tokens: billable,
        cache_read_tokens: cache_read,
        output_tokens: output,
        peak_context_tokens: peak_ctx,
        five_hour_tokens: five_h,
        tool_calls,
        tool_errors,
        friction_loops,
        hook_redirects: 0,
        quality_score: quality,
        obese,
    }))
}

fn parse_codex_facet(
    path: &Path,
    sid: &str,
    mtime: DateTime<Utc>,
    cutoff: DateTime<Utc>,
    five_hours_ago: DateTime<Utc>,
) -> Result<Option<SessionFacet>> {
    let file = File::open(path)?;
    let reader = BufReader::with_capacity(64 * 1024, file);

    let mut baseline: Option<(u64, u64, u64)> = None;
    let mut baseline_5h: Option<u64> = None;
    let mut latest: Option<(u64, u64, u64)> = None;
    let mut started_in_window = false;
    let mut started_in_5h = false;
    let mut first_line = true;
    let mut real_tasks = 0u64;
    let mut tool_calls = 0u64;
    let mut tool_errors = 0u64;
    let mut consec_errors = 0u64;
    let mut friction_loops = 0u64;
    let mut peak_ctx = 0u64;
    let mut used_equinox = false;
    let mut model: Option<String> = None;
    let mut cwd_hint: Option<String> = None;
    let mut sample_goal = String::new();

    for line in reader.lines().flatten() {
        if line.contains("equinox_") {
            used_equinox = true;
        }
        if first_line {
            first_line = false;
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if let Some(ts_str) = v.get("timestamp").and_then(|x| x.as_str()) {
                    if let Ok(ts) = DateTime::parse_from_rfc3339(ts_str) {
                        let utc = ts.with_timezone(&Utc);
                        started_in_window = utc >= cutoff;
                        started_in_5h = utc >= five_hours_ago;
                    }
                }
                if let Some(c) = v.pointer("/payload/cwd").and_then(|x| x.as_str()) {
                    cwd_hint = Some(c.to_string());
                }
            }
        }
        if model.is_none() && line.contains("\"thread_settings\"") {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if let Some(m) = v
                    .pointer("/payload/thread_settings/model")
                    .and_then(|x| x.as_str())
                {
                    if !m.is_empty() && m != "codex-auto-review" {
                        model = Some(m.to_string());
                    }
                }
            }
        }
        if line.contains("\"type\":\"user_message\"") {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                let msg = v
                    .pointer("/payload/message")
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                if msg.trim().len() >= 10 {
                    real_tasks += 1;
                    if sample_goal.is_empty() {
                        sample_goal = msg.chars().take(240).collect();
                    }
                }
            }
            continue;
        }
        if line.contains("\"function_call\"") || line.contains("\"custom_tool_call\"") {
            tool_calls += 1;
            continue;
        }
        if line.contains("\"function_call_output\"") || line.contains("\"custom_tool_call_output\"")
        {
            if line.contains("exit code 1")
                || line.contains("exit code 2")
                || line.contains("\"exit_code\":1")
                || line.contains("Process exited with code 1")
            {
                tool_errors += 1;
                consec_errors += 1;
                if consec_errors == 3 {
                    friction_loops += 1;
                }
            } else {
                consec_errors = 0;
            }
            continue;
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
        let bill = raw_in.saturating_sub(cr) + cw + out;

        if let Some(last_in) = v
            .pointer("/payload/info/last_token_usage/input_tokens")
            .and_then(|x| x.as_u64())
        {
            if last_in > peak_ctx {
                peak_ctx = last_in;
            }
        }

        let ts = v
            .get("timestamp")
            .and_then(|x| x.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.with_timezone(&Utc));

        let in_win = ts.map(|t| t >= cutoff).unwrap_or(true);
        let in_5h = ts.map(|t| t >= five_hours_ago).unwrap_or(mtime >= five_hours_ago);

        if !in_win {
            baseline = Some((bill, cr, out));
        } else {
            latest = Some((bill, cr, out));
        }
        if !in_5h {
            baseline_5h = Some(bill);
        }
    }

    let Some((lb, lcr, lo)) = latest else {
        return Ok(None);
    };
    let (bb, bcr, bo) = if started_in_window {
        (0, 0, 0)
    } else {
        baseline.unwrap_or((0, 0, 0))
    };
    let billable = lb.saturating_sub(bb);
    let cache_read = lcr.saturating_sub(bcr);
    let output = lo.saturating_sub(bo);
    if billable + cache_read == 0 {
        return Ok(None);
    }
    let five_h = if mtime >= five_hours_ago {
        if started_in_5h {
            lb
        } else {
            lb.saturating_sub(baseline_5h.unwrap_or(0))
        }
    } else {
        0
    };

    let project = cwd_hint
        .as_deref()
        .and_then(|c| Path::new(c).file_name().and_then(|s| s.to_str()))
        .unwrap_or("Codex")
        .to_string();
    let tasks = real_tasks.max(1);
    let quality = compute_frontier_quality_score(
        billable,
        cache_read,
        tasks,
        tool_calls,
        tool_errors,
        friction_loops,
        used_equinox,
    );
    let obese = peak_ctx >= 120_000 || billable >= 2_500_000;

    Ok(Some(SessionFacet {
        provider: "codex".into(),
        session_id: sid.to_string(),
        project,
        model: model.or_else(|| Some("Codex".into())),
        category: worker::classify_task_category(&sample_goal, "", &[]).into(),
        last_active_at: mtime.to_rfc3339(),
        last_active_day: mtime.format("%Y-%m-%d").to_string(),
        real_tasks: tasks,
        billable_tokens: billable,
        cache_read_tokens: cache_read,
        output_tokens: output,
        peak_context_tokens: peak_ctx,
        five_hour_tokens: five_h,
        tool_calls,
        tool_errors,
        friction_loops,
        hook_redirects: 0,
        quality_score: quality,
        obese,
    }))
}

fn parse_gemini_facet(
    path: &Path,
    sid: &str,
    mtime: DateTime<Utc>,
    cutoff: DateTime<Utc>,
    five_hours_ago: DateTime<Utc>,
) -> Result<Option<SessionFacet>> {
    let file = File::open(path)?;
    let reader = BufReader::with_capacity(64 * 1024, file);

    let (mut billable, mut cache_read, mut output, mut five_h) = (0u64, 0u64, 0u64, 0u64);
    let mut real_tasks = 0u64;
    let mut tool_calls = 0u64;
    let mut tool_errors = 0u64;
    let mut consec_errors = 0u64;
    let mut friction_loops = 0u64;
    let mut hook_redirects = 0u64;
    let mut peak_ctx = 0u64;
    let mut used_equinox = false;
    let mut model: Option<String> = None;
    let mut sample_goal = String::new();
    let mut project_hint: Option<String> = None;

    for line in reader.lines().flatten() {
        if line.contains("equinox_") {
            used_equinox = true;
        }
        if line.contains("denied by pre-tool hook") {
            hook_redirects += 1;
        }
        let is_user = line.contains("\"USER_INPUT\"");
        let is_planner = line.contains("\"PLANNER_RESPONSE\"");
        let is_err = line.contains("\"CORTEX_STEP_STATUS_ERROR\"");
        if project_hint.is_none() && (line.contains("d:/Dev/") || line.contains("D:\\\\Dev\\\\") || line.contains("c:\\\\laragon")) {
            project_hint = infer_project_from_line(&line);
        }
        if !is_user && !is_planner && !is_err {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let ts = v
            .get("created_at")
            .and_then(|x| x.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.with_timezone(&Utc));
        if let Some(t) = ts {
            if t < cutoff {
                continue;
            }
        }
        let in_5h = ts.map(|t| t >= five_hours_ago).unwrap_or(mtime >= five_hours_ago);

        if is_user {
            let txt = v
                .get("user_input")
                .or_else(|| v.get("text"))
                .and_then(|x| x.as_str())
                .unwrap_or("");
            if txt.trim().len() >= 10 {
                real_tasks += 1;
                if sample_goal.is_empty() {
                    sample_goal = txt.chars().take(240).collect();
                }
            }
        }
        if is_planner {
            let inp = v.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
            let cr = v.get("cache_read_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
            let out = v.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
            let b = inp + out;
            billable += b;
            cache_read += cr;
            output += out;
            if in_5h {
                five_h += b;
            }
            let ctx_now = inp + cr;
            if ctx_now > peak_ctx {
                peak_ctx = ctx_now;
            }
            if let Some(m) = v.get("model").and_then(|x| x.as_str()) {
                if !m.is_empty() {
                    model = Some(m.to_string());
                }
            }
            if let Some(tcs) = v.get("tool_calls").and_then(|x| x.as_array()) {
                tool_calls += tcs.len() as u64;
                if !tcs.is_empty() {
                    consec_errors = 0;
                }
            }
        }
        if is_err && !line.contains("denied by pre-tool hook") {
            tool_errors += 1;
            consec_errors += 1;
            if consec_errors == 3 {
                friction_loops += 1;
            }
        }
    }

    if billable + cache_read == 0 {
        return Ok(None);
    }
    let tasks = real_tasks.max(1);
    let quality = compute_frontier_quality_score(
        billable,
        cache_read,
        tasks,
        tool_calls,
        tool_errors,
        friction_loops,
        used_equinox || hook_redirects > 0,
    );
    let obese = peak_ctx >= 140_000 || billable >= 3_000_000;

    Ok(Some(SessionFacet {
        provider: "gemini".into(),
        session_id: sid.to_string(),
        project: project_hint.unwrap_or_else(|| "Antigravity".into()),
        model,
        category: worker::classify_task_category(&sample_goal, "", &[]).into(),
        last_active_at: mtime.to_rfc3339(),
        last_active_day: mtime.format("%Y-%m-%d").to_string(),
        real_tasks: tasks,
        billable_tokens: billable,
        cache_read_tokens: cache_read,
        output_tokens: output,
        peak_context_tokens: peak_ctx,
        five_hour_tokens: five_h,
        tool_calls,
        tool_errors,
        friction_loops,
        hook_redirects,
        quality_score: quality,
        obese,
    }))
}

/// Transparent deterministic quality/fluidity score (0..=100) for a frontier AI session:
/// - 40% tool execution accuracy (1 - error_rate)
/// - 30% low friction (penalizes 3+ consecutive error loops)
/// Equinox Unified 4-Pillar Quality Score (0..=100) for Frontier Sessions — same 50/25/15/10 scale as Arena & Work Orders:
/// - 50% Corretude (low tool execution error rate)
/// - 25% Conformidade (zero friction / retry loops per task)
/// - 15% Resiliência (disciplined token budget without bloated sessions)
/// - 10% Eficiência (prompt cache hit ratio + ecosystem reuse)
pub fn compute_frontier_quality_score(
    billable_tokens: u64,
    cache_read_tokens: u64,
    real_tasks: u64,
    tool_calls: u64,
    tool_errors: u64,
    friction_loops: u64,
    used_equinox: bool,
) -> u64 {
    let err_rate = if tool_calls > 0 {
        (tool_errors as f64 / tool_calls as f64).min(1.0)
    } else {
        0.08
    };
    // Pillar 1: Corretude (50%)
    let correctness_pts = (1.0 - err_rate) * 50.0;

    // Pillar 2: Conformidade / Zero Fricção (25%)
    let friction_ratio = (friction_loops as f64 / real_tasks.max(1) as f64).min(1.0);
    let compliance_pts = (1.0 - friction_ratio) * 25.0;

    // Pillar 3: Resiliência / Disciplina de Escopo (15%)
    let avg_tok = billable_tokens / real_tasks.max(1);
    let resilience_pts = if avg_tok <= 120_000 {
        15.0
    } else if avg_tok <= 350_000 {
        11.0
    } else if avg_tok <= 800_000 {
        6.0
    } else {
        2.0
    };

    // Pillar 4: Eficiência de Cache & Reuso (10%)
    let cache_ratio = if billable_tokens + cache_read_tokens > 0 {
        cache_read_tokens as f64 / (billable_tokens + cache_read_tokens) as f64
    } else {
        0.4
    };
    let eco_bonus = if used_equinox { 2.0 } else { 0.0 };
    let efficiency_pts = (cache_ratio * 8.0 + eco_bonus).clamp(0.0, 10.0);

    (correctness_pts + compliance_pts + resilience_pts + efficiency_pts)
        .round()
        .clamp(0.0, 100.0) as u64
}

// ============================================================================
// 2. PILLAR 3: CONTEXT DIET & MCP BLOAT AUDITOR + 5H BURN / OBESE SESSIONS
// ============================================================================

pub fn audit_context_diet(db: &Db) -> ContextDietAudit {
    let now = Utc::now();
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));

    // 1. Claude MCPs & CLAUDE.md
    let mut claude_mcps: HashSet<String> = HashSet::new();
    collect_json_mcp_keys(&home.join(".claude.json"), &mut claude_mcps);
    collect_json_mcp_keys(&home.join(".claude").join("settings.json"), &mut claude_mcps);
    if let Ok(appdata) = std::env::var("APPDATA") {
        collect_json_mcp_keys(
            &PathBuf::from(appdata).join("Claude").join("claude_desktop_config.json"),
            &mut claude_mcps,
        );
    }
    let claude_diet = build_provider_diet(
        "claude",
        "Claude Code / Desktop",
        claude_mcps.into_iter().collect(),
        &home.join(".claude").join("CLAUDE.md"),
    );

    // 2. Codex MCPs & AGENTS.md
    let codex_mcps = collect_codex_toml_mcp_keys(&home.join(".codex").join("config.toml"));
    let codex_diet = build_provider_diet(
        "codex",
        "Codex CLI / Desktop",
        codex_mcps,
        &home.join(".codex").join("AGENTS.md"),
    );

    // 3. Antigravity / Gemini MCPs & GEMINI.md
    let mut gemini_mcps: HashSet<String> = HashSet::new();
    collect_json_mcp_keys(
        &home.join(".gemini").join("antigravity").join("mcp_config.json"),
        &mut gemini_mcps,
    );
    let gemini_diet = build_provider_diet(
        "gemini",
        "Antigravity / Gemini",
        gemini_mcps.into_iter().collect(),
        &home.join(".gemini").join("GEMINI.md"),
    );

    let providers = vec![claude_diet, codex_diet, gemini_diet];
    let total_turn0: u64 = providers.iter().map(|p| p.total_turn0_tokens).sum();

    // Scan last 24h for obese sessions & 5-hour burn total
    let facets_24h = collect_session_facets(db, now - Duration::days(1), now - Duration::hours(5));
    let five_hour_burn_total: u64 = facets_24h.iter().map(|f| f.five_hour_tokens).sum();
    let mut obese_sessions: Vec<ObeseSessionAlert> = facets_24h
        .into_iter()
        .filter(|f| f.obese)
        .map(|f| ObeseSessionAlert {
            provider: f.provider.clone(),
            session_id: f.session_id.clone(),
            project: f.project.clone(),
            peak_context_tokens: f.peak_context_tokens,
            billable_tokens: f.billable_tokens,
            real_tasks: f.real_tasks,
            last_active_at: f.last_active_at.clone(),
            recommendation: format!(
                "Contexto atingiu {}k tokens em `{}`. Capture a Passagem de Bastão no Equinox e abra uma conversa limpa para cortar o gasto por turno em até 70%.",
                (f.peak_context_tokens / 1000).max(1),
                f.project
            ),
        })
        .collect();
    obese_sessions.sort_by(|a, b| b.peak_context_tokens.cmp(&a.peak_context_tokens));
    obese_sessions.truncate(6);

    let heaviest = providers.iter().max_by_key(|p| p.total_turn0_tokens);
    let top_recommendation = if let Some(h) = heaviest.filter(|p| p.total_turn0_tokens >= 12_000) {
        format!(
            "{} carrega {} servidores MCP (~{}k tokens fixos no Turno 0 antes de você digitar). Desativar MCPs ociosos por projeto economiza imediatamente 20–40% da janela.",
            h.label,
            h.mcp_count,
            h.total_turn0_tokens / 1000
        )
    } else if !obese_sessions.is_empty() {
        format!(
            "{} sessão(ões) acima de 120k de contexto nas últimas 24h — use Passagem de Bastão + `/clear` para frear o limite de 5h.",
            obese_sessions.len()
        )
    } else {
        "Dieta de contexto saudável nas 3 IAs (MCPs e arquivos de regras enxutos).".to_string()
    };

    ContextDietAudit {
        audited_at: now.to_rfc3339(),
        total_turn0_tax_tokens: total_turn0,
        providers,
        obese_sessions,
        five_hour_burn_total,
        top_recommendation,
    }
}

fn build_provider_diet(
    provider: &str,
    label: &str,
    mut mcp_names: Vec<String>,
    rules_path: &Path,
) -> ProviderContextDiet {
    mcp_names.sort();
    mcp_names.dedup();
    let mcp_count = mcp_names.len();
    // Conservative industry estimate: ~950 tokens of tool JSON schemas per connected MCP server
    let estimated_mcp_tokens = (mcp_count as u64) * 950;
    let rules_text = std::fs::read_to_string(rules_path).unwrap_or_default();
    let rules_words = rules_text.split_whitespace().count();
    let rules_tokens = ((rules_text.len() as f64) / 3.8).round() as u64;
    let total_turn0_tokens = estimated_mcp_tokens + rules_tokens;

    let mut notes = Vec::new();
    let cf_count = mcp_names
        .iter()
        .filter(|n| n.to_ascii_lowercase().starts_with("cloudflare"))
        .count();
    if cf_count >= 5 {
        notes.push(format!(
            "{cf_count} servidores Cloudflare carregados globalmente (~{}k tokens/turno mesmo em projetos locais).",
            (cf_count * 950) / 1000
        ));
    }
    if mcp_count >= 12 && cf_count < 5 {
        notes.push(format!(
            "{mcp_count} MCPs ativos no startup — considere mover servidores específicos para configs por projeto."
        ));
    }
    if rules_words >= 1200 {
        notes.push(format!(
            "Arquivo de regras com {rules_words} palavras (~{rules_tokens} tokens fixos). Transforme em roteador curto usando Skills."
        ));
    }
    if notes.is_empty() {
        notes.push("Carga de startup leve e bem equilibrada.".to_string());
    }

    let status = if total_turn0_tokens >= 14_000 || mcp_count >= 15 {
        "bloated"
    } else if total_turn0_tokens >= 6_000 || mcp_count >= 8 {
        "moderate"
    } else {
        "lean"
    };

    ProviderContextDiet {
        provider: provider.into(),
        label: label.into(),
        mcp_count,
        mcp_names,
        estimated_mcp_tokens,
        rules_file: rules_path.to_string_lossy().replace('\\', "/"),
        rules_words,
        rules_tokens,
        total_turn0_tokens,
        status: status.into(),
        notes,
    }
}

fn collect_json_mcp_keys(path: &Path, out: &mut HashSet<String>) {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return;
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return;
    };
    if let Some(obj) = v.get("mcpServers").and_then(|x| x.as_object()) {
        for k in obj.keys() {
            out.insert(k.clone());
        }
    }
}

fn collect_codex_toml_mcp_keys(path: &Path) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return vec![];
    };
    let mut keys = Vec::new();
    for line in raw.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("[mcp_servers.") {
            if let Some(name) = rest.strip_suffix(']') {
                let top = name.split('.').next().unwrap_or(name).trim_matches('"');
                if !top.is_empty() && !keys.iter().any(|k| k == top) {
                    keys.push(top.to_string());
                }
            }
        }
    }
    keys
}

// ============================================================================
// 3. PILLAR 5: PARALLEL AGENT ATTENTION RADAR & COLLISION DETECTOR
// ============================================================================

pub fn compute_attention_radar(db: &Db) -> AttentionRadar {
    static RADAR_CACHE: std::sync::OnceLock<
        std::sync::Mutex<Option<(std::time::Instant, AttentionRadar)>>,
    > = std::sync::OnceLock::new();
    let cache = RADAR_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((ts, ref cached)) = *guard {
            if ts.elapsed().as_secs() < 15 {
                return cached.clone();
            }
        }
    }

    let now = Utc::now();
    // Cap to top 10 most recent live sessions so git-status checks stay <1s on Windows
    let live = telemetry::discover_live_sessions(10);
    let radar = compute_attention_radar_for_sessions(db, &live, now, None);
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((std::time::Instant::now(), radar.clone()));
    }
    radar
}

fn compute_attention_radar_for_sessions(
    db: &Db,
    live: &[telemetry::LiveSession],
    now: DateTime<Utc>,
    force_case_insensitive: Option<bool>,
) -> AttentionRadar {
    let active_wos = db
        .list_work_orders(20)
        .unwrap_or_default()
        .into_iter()
        .filter(|w| w.status == "running" || w.status == "queued")
        .count();

    let mut agents = Vec::new();
    let mut by_repo: HashMap<String, Vec<&telemetry::LiveSession>> = HashMap::new();

    let norm_repo_key = |rp: &str| match force_case_insensitive {
        Some(ci) => crate::config::canonical_repo_key_with_case(rp, ci),
        None => crate::config::canonical_repo_key(rp),
    };

    // M27-01 + M27-02 + M28-02 + M29-02: Validate native absolute-path semantics BEFORE any
    // separator conversion AND reject surrounding whitespace verbatim (never trimming `" /repos/global"`
    // into `"/repos/global"`!):
    // - Windows drive-rooted paths (`X:\...`, `X:/...`, or `\\?\X:\...`): normalize `\` -> `/` and
    //   uppercase drive letter while preserving exact directory casing.
    // - POSIX absolute paths (`/...`): MUST start with `/` (never `\`) and preserve `\` literally
    //   as a valid filename character.
    fn format_exact_path(raw: &str) -> Option<(String, bool)> {
        if raw.is_empty()
            || raw.starts_with(char::is_whitespace)
            || raw.ends_with(char::is_whitespace)
            || raw.eq_ignore_ascii_case("global")
            || raw.contains(['\0', '\r', '\n'])
        {
            return None;
        }
        let is_win_drive_root = |s: &str| {
            let b = s.as_bytes();
            b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'/' | b'\\')
        };
        let win_candidate = raw
            .strip_prefix(r"\\?\")
            .or_else(|| raw.strip_prefix("//?/"))
            .filter(|s| is_win_drive_root(s))
            .unwrap_or(raw);
        if is_win_drive_root(win_candidate) {
            let mut norm = win_candidate.replace('\\', "/");
            while norm.len() > 3 && norm.ends_with('/') {
                norm.pop();
            }
            norm.replace_range(0..1, &norm[0..1].to_ascii_uppercase());
            let rest = &norm[3..];
            if rest.is_empty() || rest.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..") {
                return None;
            }
            return Some((norm, true));
        }
        if raw.starts_with('/') && !raw.starts_with("//") && raw.len() > 1 {
            let mut norm = raw.to_string();
            while norm.len() > 1 && norm.ends_with('/') {
                norm.pop();
            }
            let rest = &norm[1..];
            if rest.is_empty() || rest.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..") {
                return None;
            }
            return Some((norm, false));
        }
        None
    }

    fn normalize_strict_absolute_checkout_root(raw: &str) -> Option<String> {
        let (norm, is_win_abs) = format_exact_path(raw)?;
        let disk_str = if is_win_abs {
            raw.strip_prefix(r"\\?\")
                .or_else(|| raw.strip_prefix("//?/"))
                .unwrap_or(raw)
        } else {
            raw
        };
        let p = std::path::Path::new(disk_str);
        if p.exists() {
            let canon = std::fs::canonicalize(p).ok()?;
            let (canon_norm, _) = format_exact_path(&canon.to_string_lossy())?;
            if let Some(git_root) = crate::config::resolve_git_toplevel_path(&canon) {
                let root_canon = std::fs::canonicalize(&git_root).unwrap_or(git_root);
                let (root_norm, _) = format_exact_path(&root_canon.to_string_lossy())?;
                // Reject subdirectories (canon_norm != root_norm) AND wrong-case spellings (norm != root_norm)!
                if canon_norm != root_norm || norm != root_norm {
                    return None;
                }
            }
        }
        Some(norm)
    }

    // M21-04: Reuse the authoritative literal-aware `orchestrator::leases_overlap` matcher so
    // literal filenames like `*` NEVER suppress genuine concurrent-editor collision warnings!
    let mut mission_coordinated_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut lease_entries_by_repo: HashMap<String, Vec<(String, String, bool)>> = HashMap::new();
    if let Ok(leases) = db.list_active_leases(None) {
        for l in leases {
            let k = norm_repo_key(&l.repo_path);
            if !k.is_empty() {
                lease_entries_by_repo
                    .entry(k)
                    .or_default()
                    .push((l.holder_provider.to_ascii_lowercase(), l.file_pattern, l.is_literal));
            }
        }
    }
    if let Ok(missions) = db.list_missions(30) {
        for m in missions {
            if matches!(m.status.as_str(), "planning" | "running" | "active" | "in_progress") {
                let k = norm_repo_key(&m.repo_path);
                if !k.is_empty() {
                    mission_coordinated_keys.insert(k);
                }
            }
        }
    }
    // M27-01 + M27-02: Map ONLY exact case-preserved absolute checkout-root identities of active
    // sessions to their `by_repo` key. Basename-only suppression is disabled completely so capped
    // session discovery (`discover_live_sessions(10)`), `"global"` sentinels, parent-name aliases
    // (`Acme/web`), relative paths (`./src`), and wrong-case spellings can NEVER misattribute!
    let mut exact_checkout_to_repo_key: HashMap<String, String> = HashMap::new();
    for s in live {
        if let Some(ref rp) = s.repo_path {
            let k = norm_repo_key(rp);
            if !k.is_empty() {
                if let Some((exact_rp, _)) = format_exact_path(rp) {
                    let p = std::path::Path::new(rp);
                    if p.exists() {
                        if let Ok(canon) = std::fs::canonicalize(p) {
                            if let Some(git_root) = crate::config::resolve_git_toplevel_path(&canon) {
                                let root_canon = std::fs::canonicalize(&git_root).unwrap_or(git_root);
                                if let Some((root_exact, _)) = format_exact_path(&root_canon.to_string_lossy()) {
                                    exact_checkout_to_repo_key.entry(root_exact).or_insert_with(|| k.clone());
                                }
                            } else {
                                exact_checkout_to_repo_key.entry(exact_rp).or_insert_with(|| k.clone());
                                if let Some((canon_exact, _)) = format_exact_path(&canon.to_string_lossy()) {
                                    exact_checkout_to_repo_key.entry(canon_exact).or_insert_with(|| k.clone());
                                }
                            }
                        }
                    } else {
                        exact_checkout_to_repo_key.entry(exact_rp).or_insert_with(|| k.clone());
                    }
                }
            }
        }
    }
    let msg_cutoff = (now - Duration::minutes(60)).to_rfc3339();
    let mut coordinated_msg_keys: HashMap<String, std::collections::HashSet<String>> = HashMap::new();
    if let Ok(msgs) = db.list_agent_messages(None, false, 40) {
        for m in msgs {
            if m.created_at >= msg_cutoff
                && !m.from_provider.eq_ignore_ascii_case("equinox")
                && !m.from_provider.eq_ignore_ascii_case(&m.to_provider)
                && m.kind.is_coordination()
            {
                if let Some(tk) = normalize_strict_absolute_checkout_root(&m.project)
                    .and_then(|exact| exact_checkout_to_repo_key.get(&exact).cloned())
                {
                    let e = coordinated_msg_keys.entry(tk).or_default();
                    e.insert(m.from_provider.to_ascii_lowercase());
                    e.insert(m.to_provider.to_ascii_lowercase());
                }
            }
        }
    }

    for s in live {
        let last_dt = DateTime::parse_from_rfc3339(&s.last_active_at)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or(now);
        let idle_secs = (now - last_dt).num_seconds().max(0);
        let obese = s.billable_tokens >= 2_000_000 || s.cache_tokens >= 40_000_000;
        let summary_lower = s.last_summary.to_ascii_lowercase();
        let asks_user = s.last_summary.trim_end().ends_with('?')
            || summary_lower.contains("quer que eu")
            || summary_lower.contains("qual opção")
            || summary_lower.contains("aprove")
            || summary_lower.contains("aguardando");

        let (state, reason, reason_en) = if idle_secs <= 90 {
            ("working".to_string(), "Ativo agora".to_string(), "Active now".to_string())
        } else if asks_user && idle_secs <= 3600 {
            let mins = (idle_secs / 60).max(1);
            (
                "needs_attention".to_string(),
                format!("Aguardando sua resposta há {mins} min"),
                format!("Waiting for your reply ({mins}m ago)"),
            )
        } else if obese && idle_secs <= 1800 {
            (
                "needs_attention".to_string(),
                "Sessão pesada — ideal compactar ou passar bastão".to_string(),
                "High usage session — consider compacting or handoff".to_string(),
            )
        } else {
            let mins = (idle_secs / 60).max(1);
            (
                "ready".to_string(),
                format!("Última atividade há {mins} min"),
                format!("Last active {mins}m ago"),
            )
        };

        // M14-10 + M27-04: Group by exact canonical checkout path, excluding ONLY sessions whose
        // authoritative provider sandbox/permission metadata explicitly declares read-only mode.
        if idle_secs <= 300 && !s.is_read_only {
            if let Some(ref rp) = s.repo_path {
                let k = norm_repo_key(rp);
                if !k.is_empty() {
                    by_repo.entry(k).or_default().push(s);
                }
            }
        }

        agents.push(AttentionAgentItem {
            id: s.id.clone(),
            provider: s.provider.clone(),
            project: s.project.clone(),
            repo_path: s.repo_path.clone(),
            title: s.title.clone(),
            state,
            state_reason: reason,
            state_reason_en: reason_en,
            billable_tokens: s.billable_tokens,
            obese,
            dirty_files_count: s.dirty_files_count,
            last_active_at: s.last_active_at.clone(),
            idle_seconds: idle_secs,
        });
    }

    // Sort: needs_attention first, then working, then ready
    agents.sort_by_key(|a| match a.state.as_str() {
        "needs_attention" => 0,
        "working" => 1,
        _ => 2,
    });

    let mut collisions = Vec::new();
    let mut coordinated_repos: Vec<String> = Vec::new();
    for (repo_key, group) in by_repo {
        if group.len() >= 2 {
            let mut provs: Vec<String> = group.iter().map(|s| s.provider.clone()).collect();
            provs.sort();
            provs.dedup();
            let first = group[0];
            let has_active_mission = mission_coordinated_keys.contains(&repo_key);
            let has_unknown_git_state = group.iter().any(|s| s.git_discovery_error.is_some());
            let case_insensitive = force_case_insensitive.unwrap_or_else(|| {
                crate::orchestrator::repo_is_case_insensitive(
                    first.repo_path.as_deref().map(std::path::Path::new),
                )
            });
            // H16-04 + M21-04 + L21-02 + L22-02 + M24-04: Require COMPLETE, NON-TRUNCATED dirty-file
            // coverage across EVERY participating session in `group` (order-independent!), using the
            // authoritative literal-aware, case-sensitivity-aware matcher, and NEVER claim coverage
            // when Git discovery failed in any session!
            let leases_cover_collision = !has_unknown_git_state
                && lease_entries_by_repo
                    .get(&repo_key)
                    .map(|entries| {
                        let mut union_dirty: Vec<&str> = Vec::new();
                        let mut seen_dirty: std::collections::HashSet<&str> = std::collections::HashSet::new();
                        for sess in &group {
                            let sess_dirty = if !sess.dirty_files_all.is_empty() {
                                &sess.dirty_files_all
                            } else {
                                &sess.dirty_files_preview
                            };
                            if sess.dirty_files_count > 0 && sess_dirty.len() < sess.dirty_files_count {
                                // Truncated dirty-file snapshot in any participant -> cannot prove full coverage!
                                return false;
                            }
                            for f in sess_dirty {
                                if seen_dirty.insert(f.as_str()) {
                                    union_dirty.push(f.as_str());
                                }
                            }
                        }
                        !union_dirty.is_empty()
                            && union_dirty.iter().all(|f| {
                                entries.iter().any(|(h, pat, is_lit)| {
                                    provs.iter().any(|p| p.eq_ignore_ascii_case(h))
                                        && crate::orchestrator::leases_overlap_with_case(
                                            pat,
                                            *is_lit,
                                            f,
                                            true,
                                            case_insensitive,
                                        )
                                })
                            })
                    })
                    .unwrap_or(false);
            let has_any_repo_lease = lease_entries_by_repo
                .get(&repo_key)
                .map(|entries| !entries.is_empty())
                .unwrap_or(false);
            let partial_lease_coverage = has_any_repo_lease && !leases_cover_collision;
            let msg_covers_participants = coordinated_msg_keys
                .get(&repo_key)
                .map(|parts| {
                    provs.len() >= 2 && provs.iter().all(|p| parts.contains(&p.to_ascii_lowercase()))
                })
                .unwrap_or(false);
            let is_coordinated = has_active_mission || leases_cover_collision || msg_covers_participants;

            // Preserve coordination status separately even when Git state is unknown!
            if is_coordinated && !coordinated_repos.contains(&repo_key) {
                coordinated_repos.push(repo_key.clone());
            }
            // M22-03: Never allow ANY coordination shortcut (active mission, participant messages,
            // or leases) to suppress a collision alert while Git state is indeterminate!
            if is_coordinated && !has_unknown_git_state {
                continue;
            }

            let very_recent_writers = group.iter().filter(|s| {
                DateTime::parse_from_rfc3339(&s.last_active_at)
                    .map(|d| (now - d.with_timezone(&Utc)).num_seconds() <= 180)
                    .unwrap_or(false)
            }).count();
            let any_dirty = group.iter().any(|s| s.dirty_files_count > 0);
            // Flag genuine uncoordinated concurrent editors (dirty checkout OR indeterminate Git state!)
            if (any_dirty || has_unknown_git_state)
                && (provs.len() >= 2 || very_recent_writers >= 2)
            {
                // L23-01 + M24-03: Aggregate ONLY real dirty file paths across ALL sessions in the
                // group (independent of order!), transporting `git_status_unavailable` and
                // `coordination_recorded` as dedicated structured fields so diagnostic prose NEVER
                // leaks into selectable `literal_files` leases or gets hidden by 3-file truncation!
                let mut preview: Vec<String> = Vec::new();
                for sess in &group {
                    for f in &sess.dirty_files_preview {
                        if !preview.contains(f) && preview.len() < 8 {
                            preview.push(f.clone());
                        }
                    }
                }
                collisions.push(RepoCollisionAlert {
                    project: first.project.clone(),
                    repo_path: first.repo_path.clone().unwrap_or_default(),
                    providers: provs,
                    session_count: group.len(),
                    dirty_files_preview: preview,
                    git_status_unavailable: has_unknown_git_state,
                    coordination_recorded: is_coordinated,
                    partial_lease_coverage,
                });
            }
        }
    }
    // H16-04: Only surface active missions (not arbitrary unrelated single-file leases!) unconditionally as coordinated
    for k in mission_coordinated_keys {
        if !coordinated_repos.contains(&k) {
            coordinated_repos.push(k);
        }
    }

    let needs_attention_count = agents.iter().filter(|a| a.state == "needs_attention").count();
    let working_count = agents.iter().filter(|a| a.state == "working").count();
    let ready_count = agents.iter().filter(|a| a.state == "ready").count();

    AttentionRadar {
        updated_at: now.to_rfc3339(),
        needs_attention_count,
        working_count,
        ready_count,
        active_work_orders: active_wos,
        collisions,
        coordinated_repos,
        agents,
    }
}

// ============================================================================
// 4. PILLAR 2: IDLE LOCAL GPU ANALYST + STANDALONE /insights HTML GENERATOR
// ============================================================================

/// Called periodically from the background scheduler. Only runs on the free local GPU when:
/// 1) `idle_insights_enabled == true`
/// 2) Local Work Order queue is completely empty
/// 3) No Work Order or live session activity within `idle_insights_min_idle_mins`
/// 4) Cooldown (`idle_insights_cooldown_hours`) has elapsed since last report
/// 5) System RAM has >= `effective_min_free_ram_mb + 2048` free AND GPU utilization < 25%
pub async fn maybe_run_idle_insights(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
) -> Result<bool> {
    if !cfg.routing.idle_insights_enabled
        || !worker::queue_is_empty()
        || engine.should_defer_background_ollama().await
    {
        return Ok(false);
    }
    if IDLE_ANALYST_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Ok(false);
    }
    let _reset = ResetBoolGuard(&IDLE_ANALYST_RUNNING);

    let now = Utc::now();
    // Cooldown check
    if let Ok(Some(last)) = db.latest_insight_report() {
        if let Ok(ts) = DateTime::parse_from_rfc3339(&last.created_at) {
            let mins_since = (now - ts.with_timezone(&Utc)).num_minutes();
            let cooldown_mins = (cfg.routing.idle_insights_cooldown_hours.max(1) as i64) * 60;
            if mins_since < cooldown_mins {
                return Ok(false);
            }
        }
    }

    // Idle check: no recent Work Order activity
    let min_idle_secs = (cfg.routing.idle_insights_min_idle_mins.max(5) as i64) * 60;
    if let Ok(Some(last_wo)) = db.last_work_order_activity_iso() {
        if let Ok(ts) = DateTime::parse_from_rfc3339(&last_wo) {
            if (now - ts.with_timezone(&Utc)).num_seconds() < min_idle_secs {
                return Ok(false);
            }
        }
    }

    // Idle check: no actively writing session right now
    let radar = compute_attention_radar(db);
    if radar.working_count > 0 || radar.active_work_orders > 0 {
        return Ok(false);
    }

    // Hardware safety check: generous free RAM + GPU < 25% busy
    let hw = config::detect_hardware();
    let vram_total = hw.gpu.as_ref().map(|g| g.vram_total_mb);
    let safe_ram = cfg.effective_min_free_ram_mb(vram_total) + 2048;
    if hw.ram_available_mb < safe_ram {
        return Ok(false);
    }
    if let Some(ref g) = hw.gpu {
        if g.utilization_pct >= 25 {
            return Ok(false);
        }
    }

    // Only run automatically if a local engine is reachable
    let st = engine.status(&cfg.local_engine).await;
    if st.status != "ready" {
        return Ok(false);
    }

    let _ = generate_insight_report(db, cfg, engine, tx, 7, "idle_auto").await?;
    Ok(true)
}

struct ResetBoolGuard<'a>(&'a AtomicBool);
impl Drop for ResetBoolGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

pub async fn generate_insight_report(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    window_days: u32,
    trigger_source: &str,
) -> Result<FullInsightReport> {
    let days = window_days.clamp(1, 30);
    let benchmark = compute_benchmark_report(db, days, None);
    let context_diet = audit_context_diet(db);
    let fallback_narrative = build_deterministic_narrative(&benchmark, &context_diet);

    // Phase 2: Enrich with free local GPU synthesis (fails over cleanly to deterministic narrative if offline)
    let (narrative, generated_by) =
        match synthesize_narrative_locally(cfg, engine, &benchmark, &context_diet).await {
            Ok((narr, model)) => (narr, model),
            Err(_) => (fallback_narrative, "equinox-deterministic".to_string()),
        };

    let now = Utc::now();
    let id = format!("ins_{}", &Uuid::new_v4().simple().to_string()[..10]);
    let mut full = FullInsightReport {
        id: id.clone(),
        window_days: days,
        generated_by_model: generated_by.clone(),
        trigger_source: trigger_source.to_string(),
        created_at: now.to_rfc3339(),
        html_path: None,
        benchmark,
        context_diet,
        narrative,
    };

    // Write standalone Claude-/insights-style HTML report to ~/.equinox/insights/
    let insights_dir = EquinoxConfig::home_dir().join("insights");
    let _ = std::fs::create_dir_all(&insights_dir);
    let fname = format!("equinox-insights-{}.html", now.format("%Y-%m-%d-%H%M"));
    let html_file = insights_dir.join(&fname);
    let html = render_insights_html(&full);
    if std::fs::write(&html_file, &html).is_ok() {
        full.html_path = Some(html_file.to_string_lossy().replace('\\', "/"));
    }

    let row = InsightReportRow {
        id: full.id.clone(),
        window_days: days as i64,
        generated_by_model: generated_by.clone(),
        trigger_source: trigger_source.to_string(),
        headline: full.narrative.headline.clone(),
        payload_json: serde_json::to_string(&full)?,
        html_path: full.html_path.clone(),
        created_at: full.created_at.clone(),
    };
    db.insert_insight_report(&row)?;
    let _ = db.log_event(
        "insights",
        "local",
        &format!("Equinox Insights gerado ({}d · {})", days, short_model_label(&generated_by)),
        &full.narrative.headline,
        0,
        0,
    );
    let _ = tx.send(
        json!({
            "type": "insights_updated",
            "data": { "id": full.id, "trigger": trigger_source, "headline": full.narrative.headline }
        })
        .to_string(),
    );
    Ok(full)
}

async fn synthesize_narrative_locally(
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    bm: &BenchmarkReport,
    diet: &ContextDietAudit,
) -> Result<(InsightsNarrative, String)> {
    let compact_input = json!({
        "window_days": bm.window_days,
        "summary": bm.summary,
        "providers": bm.providers.iter().map(|p| json!({
            "label": p.label,
            "tasks": p.tasks_count,
            "avg_tokens_per_task": p.avg_tokens_per_task,
            "quality": p.quality_score,
            "cache_hit_pct": p.cache_hit_pct,
            "tool_error_pct": p.tool_error_rate_pct,
            "friction_loops": p.friction_loops,
            "tokens_saved": p.tokens_saved,
            "five_hour_burn": p.five_hour_burn_tokens
        })).collect::<Vec<_>>(),
        "local_models": bm.local_models,
        "projects": bm.projects.iter().take(5).collect::<Vec<_>>(),
        "context_diet": {
            "total_turn0_tokens": diet.total_turn0_tax_tokens,
            "top_recommendation": diet.top_recommendation,
            "providers": diet.providers.iter().map(|d| json!({
                "label": d.label,
                "mcp_count": d.mcp_count,
                "turn0_tokens": d.total_turn0_tokens,
                "rules_words": d.rules_words,
                "notes": d.notes
            })).collect::<Vec<_>>(),
            "obese_sessions_count": diet.obese_sessions.len()
        }
    });

    let prompt = format!(
        r#"Você é o Analista Principal do Equinox (estilo relatório /insights do Claude, porém analisando TODO o ecossistema multi-IA: Claude + Codex + Antigravity + GPU Local).
Com base EXCLUSIVAMENTE nos dados reais abaixo, produza um diagnóstico prático, direto e acionável em português do Brasil (pt-BR).
Responda SOMENTE com um objeto JSON válido com exatamente estas chaves:
{{
  "headline": "Frase editorial curta resumindo o estado do ecossistema (máx 110 chars)",
  "at_a_glance": ["3 a 4 pontos objetivos citando números reais"],
  "whats_working": [{{"title":"...", "detail":"...", "metric":"ex: 92/100"}}],
  "friction_patterns": [{{"severity":"high|medium|low", "title":"...", "detail":"...", "affected_provider":"Claude|Codex|Antigravity|IA Local", "fix":"ação concreta"}}],
  "rule_suggestions": [{{"title":"Regra curta", "scope":"global ou nome do projeto", "rule_text":"1-2 frases prontas para colar em CLAUDE.md/AGENTS.md/GEMINI.md", "rationale":"por que isso economiza tokens/bugs"}}],
  "code_and_flow_tips": [{{"project":"nome do projeto ou Ecossistema", "title":"...", "detail":"...", "impact":"ex: -30% tokens/turno"}}],
  "on_the_horizon": [{{"title":"...", "detail":"..."}}]
}}

Dados reais do ecossistema:
{}"#,
        serde_json::to_string(&compact_input)?
    );

    let msgs = vec![
        json!({"role": "system", "content": "Responda estritamente em JSON válido em pt-BR, sem blocos markdown extras, baseando-se apenas nos dados fornecidos."}),
        json!({"role": "user", "content": prompt}),
    ];
    // F-H01: Local GPU Insights narrative MUST remain strictly loopback-only!
    let resp = engine.chat_loopback_only(&cfg.local_engine, &msgs, None, 0.25, 2200).await?;
    let trimmed = resp.content.trim();
    let json_slice = if let (Some(s), Some(e)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if e > s { &trimmed[s..=e] } else { trimmed }
    } else {
        trimmed
    };
    let parsed: InsightsNarrative = serde_json::from_str(json_slice)?;
    if parsed.headline.trim().is_empty() {
        anyhow::bail!("Local model returned empty headline");
    }
    Ok((parsed, resp.model))
}

pub fn build_deterministic_narrative(
    bm: &BenchmarkReport,
    diet: &ContextDietAudit,
) -> InsightsNarrative {
    let best_frontier = bm
        .providers
        .iter()
        .filter(|p| p.tasks_count > 0)
        .max_by(|a, b| {
            a.quality_score
                .partial_cmp(&b.quality_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    let best_local = bm.local_models.first();

    let headline = match (best_frontier, best_local) {
        (Some(bf), Some(bl)) => format!(
            "{} lidera em qualidade ({:.0}/100) enquanto {} sustenta o offload local ({:.0}/100).",
            bf.label,
            bf.quality_score,
            short_model_label(&bl.model),
            bl.quality_score
        ),
        (Some(bf), None) => format!(
            "Ecossistema com qualidade média {:.0}/100 e {} liderando em fluidez ({:.0}/100).",
            bm.summary.ecosystem_quality_score, bf.label, bf.quality_score
        ),
        _ => "Observatório pronto — execute sessões ou Work Orders para acumular dados reais."
            .to_string(),
    };

    let mut at_a_glance = vec![
        format!(
            "{} tarefas reais analisadas em {} sessões ({} dias) com média de {} tokens/tarefa.",
            bm.summary.total_tasks,
            bm.summary.total_sessions,
            bm.window_days,
            fmt_tok_short(bm.summary.avg_tokens_per_task)
        ),
        format!(
            "Economia acumulada via Equinox: {} tokens (~US$ {:.2} equivalentes em API).",
            fmt_tok_short(bm.summary.total_tokens_saved),
            bm.summary.est_usd_saved
        ),
        format!(
            "Imposto de Turno 0 (MCPs + regras globais): ~{} tokens carregados no startup somando as 3 IAs.",
            fmt_tok_short(diet.total_turn0_tax_tokens)
        ),
    ];
    if let Some(bl) = best_local {
        at_a_glance.push(format!(
            "Melhor modelo local no seu código: {} ({:.0}/100 · {:.0}% verify pass em {} Work Orders).",
            short_model_label(&bl.model),
            bl.quality_score,
            bl.verify_pass_pct,
            bl.work_orders
        ));
    }

    let mut whats_working = Vec::new();
    if let Some(bf) = best_frontier {
        whats_working.push(InsightStrength {
            title: format!("Alta fluidez no {}", bf.label),
            detail: format!(
                "Manteve {:.1}% de aproveitamento de cache e apenas {:.1}% de erro em ferramentas ao longo de {} tarefas.",
                bf.cache_hit_pct, bf.tool_error_rate_pct, bf.tasks_count
            ),
            metric: format!("{:.0}/100", bf.quality_score),
        });
    }
    if let Some(bl) = best_local {
        whats_working.push(InsightStrength {
            title: format!("Offload gratuito com {}", short_model_label(&bl.model)),
            detail: format!(
                "Entrega {:.0}% de diffs reais em média de {:.1} passos/tarefa (destaque em {}).",
                bl.real_diff_pct, bl.avg_steps, bl.best_category
            ),
            metric: format!("{:.0}% verify", bl.verify_pass_pct),
        });
    }

    let mut friction_patterns = Vec::new();
    for pd in &diet.providers {
        if pd.status == "bloated" {
            friction_patterns.push(InsightFriction {
                severity: "high".into(),
                title: format!("Imposto de MCP elevado no {}", pd.label),
                detail: format!(
                    "{} servidores MCP ativos carregam ~{} tokens fixos antes da primeira mensagem.",
                    pd.mcp_count,
                    fmt_tok_short(pd.total_turn0_tokens)
                ),
                affected_provider: pd.label.clone(),
                fix: "Mova MCPs específicos (como Cloudflare/QGIS/Playwright) para configs por repositório e mantenha globalmente só os essenciais.".into(),
            });
        }
    }
    if !diet.obese_sessions.is_empty() {
        let top = &diet.obese_sessions[0];
        friction_patterns.push(InsightFriction {
            severity: "high".into(),
            title: format!("{} sessão(ões) obesa(s) multiplicando gasto de cota", diet.obese_sessions.len()),
            detail: format!(
                "Maior pico: {} tokens de contexto em `{}` ({}). Conversas maratonas aceleram o limite de 5h.",
                fmt_tok_short(top.peak_context_tokens),
                top.project,
                top.provider
            ),
            affected_provider: top.provider.clone(),
            fix: "Capture a Passagem de Bastão no Equinox e recomece com `/clear` ao cruzar 120k tokens.".into(),
        });
    }
    for p in &bm.providers {
        if p.friction_loops > 0 {
            friction_patterns.push(InsightFriction {
                severity: if p.friction_rate_pct >= 15.0 { "high" } else { "medium" }.into(),
                title: format!("Loops de erro recorrentes no {}", p.label),
                detail: format!(
                    "{} sequências de 3+ erros consecutivos de ferramenta ({:.1}% taxa de erro).",
                    p.friction_loops, p.tool_error_rate_pct
                ),
                affected_provider: p.label.clone(),
                fix: "Adicione o comando exato de teste/build na regra SSOT do repositório para evitar tentativa-e-erro.".into(),
            });
        }
    }

    let mut rule_suggestions = vec![
        InsightRuleSuggestion {
            title: "Limitar workers de teste para proteger RAM".into(),
            scope: "global".into(),
            rule_text: "Ao rodar Vitest/Jest/PHPUnit em paralelo, limite a concorrência (`--maxWorkers=2`) para evitar picos de RAM quando múltiplas IAs estiverem abertas.".into(),
            rationale: "Evita que 4–5 suítes paralelas consumam 15+ GB de RAM e travem a GPU local.".into(),
        },
        InsightRuleSuggestion {
            title: "Passagem de bastão automática antes de estourar contexto".into(),
            scope: "global".into(),
            rule_text: "Ao concluir uma fase ou cruzar ~120k tokens de contexto, salve o estado via `equinox_handoff_session` e reinicie em conversa limpa para preservar cota e qualidade.".into(),
            rationale: "Sessões curtas com handoff limpo consomem até 60% menos tokens faturáveis por tarefa.".into(),
        },
    ];
    if bm.local_models.len() >= 2 {
        let top_lm = &bm.local_models[0];
        rule_suggestions.push(InsightRuleSuggestion {
            title: "Escopo enxuto de Work Orders locais".into(),
            scope: "global".into(),
            rule_text: format!(
                "Envie Work Orders focados (1–3 arquivos, caminhos relativos e `verify_cmd` funcional, não só sintaxe) para `{}` atingir máxima taxa de acerto de primeira.",
                short_model_label(&top_lm.model)
            ),
            rationale: "Specs diretas com teste funcional eliminam bugs silenciosos de runtime.".into(),
        });
    }

    let mut code_and_flow_tips = Vec::new();
    if let Some(proj) = bm.projects.first() {
        code_and_flow_tips.push(InsightCodeTip {
            project: proj.project.clone(),
            title: format!("Maior concentração de consumo em `{}`", proj.project),
            detail: format!(
                "{} tarefas ({} tokens/tarefa em média). Mantenha testes unitários e refatorações mecânicas delegadas via `equinox_offload_task`.",
                proj.tasks,
                fmt_tok_short(proj.avg_tokens_per_task)
            ),
            impact: "Até -50% de consumo nas assinaturas".into(),
        });
    }
    code_and_flow_tips.push(InsightCodeTip {
        project: "Ecossistema".into(),
        title: "Use Auditoria 1-Rodada em diffs críticos".into(),
        detail: "Em Work Orders complexos (scripts paralelos ou regras de negócio), clique em 'Auditar Diff (2ª Opinião)' na aba Tarefas antes de aplicar para pegar bugs de runtime.".into(),
        impact: "Menos regressões sem debate infinito".into(),
    });

    let on_the_horizon = vec![
        InsightHorizon {
            title: "Perfis de MCP sob medida por projeto".into(),
            detail: "Separar MCPs pesados (Cloudflare, Playwright, Figma) dos repositórios locais reduz o imposto de Turno 0 em milhares de tokens por dia.".into(),
        },
        InsightHorizon {
            title: "Roteamento automático por categoria de tarefa".into(),
            detail: "Use `GPT-OSS 20B` para lógica/features locais e `Qwen 3.5 9B` para scripts rápidos, mocks e traduções — combinando qualidade e velocidade.".into(),
        },
    ];

    InsightsNarrative {
        headline,
        at_a_glance,
        whats_working,
        friction_patterns,
        rule_suggestions,
        code_and_flow_tips,
        on_the_horizon,
    }
}

// ============================================================================
// 5. STANDALONE EDITORIAL HTML REPORT (Claude /insights aesthetic, Apple Light)
// ============================================================================

pub fn render_insights_html(report: &FullInsightReport) -> String {
    let bm = &report.benchmark;
    let diet = &report.context_diet;
    let n = &report.narrative;

    let mut prov_rows = String::new();
    for p in &bm.providers {
        prov_rows.push_str(&format!(
            "<tr><td><strong>{}</strong><div class='sub'>{}</div></td><td class='num'>{}</td><td class='num'>{}</td><td class='num'><strong>{:.0}</strong>/100</td><td class='num'>{:.1}%</td><td class='num'>{:.1}%</td><td class='num green'>{}</td></tr>",
            esc(&p.label),
            esc(p.top_model.as_deref().unwrap_or("—")),
            p.tasks_count,
            fmt_tok_short(p.avg_tokens_per_task),
            p.quality_score,
            p.cache_hit_pct,
            p.tool_error_rate_pct,
            fmt_tok_short(p.tokens_saved)
        ));
    }

    let mut local_rows = String::new();
    for m in &bm.local_models {
        local_rows.push_str(&format!(
            "<tr><td><strong>{}</strong><div class='sub'>Destaque: {}</div></td><td class='num'>{}</td><td class='num'><strong>{:.0}</strong>/100</td><td class='num'>{:.0}%</td><td class='num'>{:.0}%</td><td class='num'>{:.1}</td><td class='num'>{:.1}s</td></tr>",
            esc(&short_model_label(&m.model)),
            esc(&m.best_category),
            m.work_orders,
            m.quality_score,
            m.verify_pass_pct,
            m.real_diff_pct,
            m.avg_steps,
            m.avg_duration_secs
        ));
    }
    if local_rows.is_empty() {
        local_rows.push_str("<tr><td colspan='7' class='sub'>Nenhum Work Order concluído nesta janela ainda.</td></tr>");
    }

    let mut glance_li = String::new();
    for g in &n.at_a_glance {
        glance_li.push_str(&format!("<li>{}</li>", esc(g)));
    }

    let mut work_cards = String::new();
    for w in &n.whats_working {
        work_cards.push_str(&format!(
            "<div class='callout green'><div class='callout-top'><strong>{}</strong><span class='badge green'>{}</span></div><p>{}</p></div>",
            esc(&w.title),
            esc(&w.metric),
            esc(&w.detail)
        ));
    }

    let mut fric_cards = String::new();
    for f in &n.friction_patterns {
        let cls = if f.severity == "high" { "red" } else { "amber" };
        fric_cards.push_str(&format!(
            "<div class='callout {cls}'><div class='callout-top'><strong>{}</strong><span class='badge {cls}'>{}</span></div><p>{}</p><div class='fix'><strong>Correção:</strong> {}</div></div>",
            esc(&f.title),
            esc(&f.affected_provider),
            esc(&f.detail),
            esc(&f.fix)
        ));
    }
    if fric_cards.is_empty() {
        fric_cards.push_str("<div class='callout green'><strong>Nenhuma fricção crítica detectada</strong><p>Suas sessões nesta janela fluíram sem gargalos graves.</p></div>");
    }

    let mut rule_cards = String::new();
    for (idx, r) in n.rule_suggestions.iter().enumerate() {
        rule_cards.push_str(&format!(
            "<div class='rule-box'><div class='callout-top'><strong>{}</strong><span class='badge blue'>{}</span></div><pre id='rule-{idx}'>{}</pre><div class='rule-foot'><span class='sub'>{}</span><button class='copy-btn' onclick=\"copyRule('rule-{idx}', this)\">Copiar regra</button></div></div>",
            esc(&r.title),
            esc(&r.scope),
            esc(&r.rule_text),
            esc(&r.rationale)
        ));
    }

    let mut tips_html = String::new();
    for t in &n.code_and_flow_tips {
        tips_html.push_str(&format!(
            "<div class='tip-card'><div class='callout-top'><strong>{}</strong><span class='badge blue'>{} · {}</span></div><p>{}</p></div>",
            esc(&t.title),
            esc(&t.project),
            esc(&t.impact),
            esc(&t.detail)
        ));
    }

    let mut horizon_html = String::new();
    for h in &n.on_the_horizon {
        horizon_html.push_str(&format!(
            "<div class='tip-card'><strong>{}</strong><p>{}</p></div>",
            esc(&h.title),
            esc(&h.detail)
        ));
    }

    let quadrant_svg = build_quadrant_svg(&bm.quadrant_points);
    let daily_svg = build_daily_bars_svg(&bm.daily_series);

    format!(
        r##"<!doctype html>
<html lang="pt-BR">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>Equinox Insights — Relatório do Ecossistema Multi-IA ({days} dias)</title>
<style>
  :root {{
    --bg: #f5f5f7; --card: #ffffff; --subtle: #f2f2f5;
    --ink1: #1d1d1f; --ink2: #515154; --ink3: #86868b;
    --line: rgba(0,0,0,0.08); --blue: #0071e3;
    --green: #1e8e3e; --green-bg: #eaf7ee;
    --amber: #b25900; --amber-bg: #fff4e5;
    --red: #c92a2a; --red-bg: #fdecec;
  }}
  * {{ box-sizing: border-box; }}
  body {{
    margin: 0; background: var(--bg); color: var(--ink1);
    font-family: -apple-system, BlinkMacSystemFont, 'SF Pro Display', 'Segoe UI', system-ui, sans-serif;
    font-size: 14px; line-height: 1.55; -webkit-font-smoothing: antialiased;
  }}
  .wrap {{ max-width: 980px; margin: 0 auto; padding: 36px 24px 72px; }}
  .hero {{ margin-bottom: 24px; }}
  .eyebrow {{ font-size: 12px; font-weight: 600; color: var(--blue); text-transform: uppercase; letter-spacing: .06em; }}
  h1 {{ margin: 6px 0 8px; font-size: 30px; letter-spacing: -.03em; line-height: 1.15; }}
  .meta {{ color: var(--ink3); font-size: 13px; }}
  .kpi-grid {{ display: grid; grid-template-columns: repeat(4, 1fr); gap: 14px; margin: 22px 0; }}
  .kpi {{ background: var(--card); border: 1px solid var(--line); border-radius: 16px; padding: 18px; }}
  .kpi-label {{ font-size: 12px; color: var(--ink3); font-weight: 500; }}
  .kpi-val {{ font-size: 26px; font-weight: 700; letter-spacing: -.03em; margin-top: 4px; font-variant-numeric: tabular-nums; }}
  .kpi-sub {{ font-size: 12px; color: var(--ink2); margin-top: 4px; }}
  .card {{ background: var(--card); border: 1px solid var(--line); border-radius: 18px; padding: 22px 24px; margin-bottom: 20px; box-shadow: 0 2px 14px rgba(0,0,0,0.03); }}
  h2 {{ margin: 0 0 12px; font-size: 18px; letter-spacing: -.02em; }}
  .grid-2 {{ display: grid; grid-template-columns: 1fr 1fr; gap: 18px; }}
  ul.glance {{ margin: 0; padding-left: 18px; color: var(--ink2); }}
  ul.glance li {{ margin-bottom: 6px; }}
  table {{ width: 100%; border-collapse: collapse; font-size: 13px; }}
  th {{ text-align: left; font-size: 11.5px; color: var(--ink3); font-weight: 600; padding: 8px 10px; border-bottom: 1px solid var(--line); }}
  td {{ padding: 10px; border-bottom: 1px solid var(--line); vertical-align: middle; }}
  td.num, th.num {{ text-align: right; font-variant-numeric: tabular-nums; }}
  td.green {{ color: var(--green); font-weight: 600; }}
  .sub {{ font-size: 12px; color: var(--ink3); }}
  .callout {{ border-radius: 14px; padding: 14px 16px; margin-bottom: 10px; border: 1px solid var(--line); }}
  .callout.green {{ background: var(--green-bg); border-color: rgba(30,142,62,0.18); }}
  .callout.amber {{ background: var(--amber-bg); border-color: rgba(178,89,0,0.18); }}
  .callout.red {{ background: var(--red-bg); border-color: rgba(201,42,42,0.18); }}
  .callout p {{ margin: 6px 0 0; color: var(--ink2); }}
  .callout-top {{ display: flex; justify-content: space-between; align-items: center; gap: 10px; flex-wrap: wrap; }}
  .fix {{ margin-top: 8px; font-size: 12.5px; color: var(--ink1); }}
  .badge {{ font-size: 11.5px; font-weight: 600; padding: 2px 9px; border-radius: 999px; }}
  .badge.green {{ background: #fff; color: var(--green); }}
  .badge.amber {{ background: #fff; color: var(--amber); }}
  .badge.red {{ background: #fff; color: var(--red); }}
  .badge.blue {{ background: rgba(0,113,227,0.1); color: var(--blue); }}
  .rule-box {{ background: var(--subtle); border-radius: 14px; padding: 14px 16px; margin-bottom: 10px; }}
  .rule-box pre {{ margin: 8px 0; white-space: pre-wrap; font-family: ui-monospace, 'SF Mono', Consolas, monospace; font-size: 12.5px; background: #fff; padding: 10px 12px; border-radius: 10px; border: 1px solid var(--line); }}
  .rule-foot {{ display: flex; justify-content: space-between; align-items: center; gap: 10px; flex-wrap: wrap; }}
  .copy-btn {{ border: 1px solid var(--line); background: #fff; color: var(--ink1); padding: 5px 12px; border-radius: 999px; font-size: 12px; font-weight: 600; cursor: pointer; }}
  .copy-btn:hover {{ background: var(--blue); color: #fff; border-color: var(--blue); }}
  .tip-card {{ background: var(--subtle); border-radius: 14px; padding: 14px 16px; margin-bottom: 10px; }}
  .tip-card p {{ margin: 6px 0 0; color: var(--ink2); }}
  @media (max-width: 760px) {{ .kpi-grid, .grid-2 {{ grid-template-columns: 1fr; }} }}
  @media print {{ body {{ background: #fff; }} .copy-btn {{ display: none; }} .card {{ box-shadow: none; break-inside: avoid; }} }}
</style>
</head>
<body>
<div class="wrap">
  <div class="hero">
    <div class="eyebrow">Equinox Insights · Relatório Multi-IA ({days} dias)</div>
    <h1>{headline}</h1>
    <div class="meta">Gerado em {created} · Analista: {model} ({trigger}) · Claude + Codex + Antigravity + GPU Local</div>
  </div>

  <div class="kpi-grid">
    <div class="kpi"><div class="kpi-label">Qualidade do Ecossistema</div><div class="kpi-val">{eco_q:.0}<span style="font-size:15px;color:var(--ink3)">/100</span></div><div class="kpi-sub">Fricção média: {fric:.1}%</div></div>
    <div class="kpi"><div class="kpi-label">Tokens Médios / Tarefa</div><div class="kpi-val">{avg_tok}</div><div class="kpi-sub">{tasks} tarefas · {sess} sessões</div></div>
    <div class="kpi"><div class="kpi-label">Economia via GPU Local</div><div class="kpi-val" style="color:var(--green)">{saved}</div><div class="kpi-sub">~US$ {usd:.2} equiv. ({wo_cnt} Work Orders)</div></div>
    <div class="kpi"><div class="kpi-label">Imposto de Turno 0 (MCP+Regras)</div><div class="kpi-val">{turn0}</div><div class="kpi-sub">{obese} sessão(ões) obesa(s) (24h)</div></div>
  </div>

  <div class="card">
    <h2>Em Resumo (At a Glance)</h2>
    <ul class="glance">{glance_li}</ul>
  </div>

  <div class="grid-2">
    <div class="card">
      <h2>Matriz Qualidade × Tokens por Tarefa</h2>
      <div class="sub" style="margin-bottom:10px">Canto superior esquerdo = Alta qualidade com menor consumo de tokens.</div>
      {quadrant_svg}
    </div>
    <div class="card">
      <h2>Ritmo Diário (Consumo vs. Economia)</h2>
      <div class="sub" style="margin-bottom:10px">Distribuição diária de tokens faturáveis nas 3 IAs e economia local.</div>
      {daily_svg}
    </div>
  </div>

  <div class="card">
    <h2>Benchmark por IA Frontier</h2>
    <table>
      <thead><tr><th>IA / Modelo Principal</th><th class="num">Tarefas</th><th class="num">Tok/Tarefa</th><th class="num">Qualidade</th><th class="num">Cache Hit</th><th class="num">Erro Tool</th><th class="num">Poupados</th></tr></thead>
      <tbody>{prov_rows}</tbody>
    </table>
  </div>

  <div class="card">
    <h2>Leaderboard de Modelos Locais (Seus Repositórios Reais)</h2>
    <table>
      <thead><tr><th>Modelo Local</th><th class="num">Work Orders</th><th class="num">Qualidade</th><th class="num">Verify Pass</th><th class="num">Diff Real</th><th class="num">Passos</th><th class="num">Tempo</th></tr></thead>
      <tbody>{local_rows}</tbody>
    </table>
  </div>

  <div class="grid-2">
    <div class="card"><h2>O que está voando</h2>{work_cards}</div>
    <div class="card"><h2>Onde há fricção</h2>{fric_cards}</div>
  </div>

  <div class="card">
    <h2>Sugestões Prontas para Regras (CLAUDE.md · AGENTS.md · GEMINI.md)</h2>
    {rule_cards}
  </div>

  <div class="grid-2">
    <div class="card"><h2>Dicas de Fluxo & Código</h2>{tips_html}</div>
    <div class="card"><h2>No Horizonte (Próximo Nível)</h2>{horizon_html}</div>
  </div>
</div>
<script>
function copyRule(id, btn) {{
  const text = document.getElementById(id).innerText;
  navigator.clipboard.writeText(text).then(() => {{
    const prev = btn.innerText; btn.innerText = 'Copiado!';
    setTimeout(() => btn.innerText = prev, 1600);
  }});
}}
</script>
</body>
</html>"##,
        days = report.window_days,
        headline = esc(&n.headline),
        created = esc(&report.created_at),
        model = esc(&short_model_label(&report.generated_by_model)),
        trigger = if report.trigger_source == "idle_auto" { "Automático (Tempo Ocioso)" } else { "Sob demanda" },
        eco_q = bm.summary.ecosystem_quality_score,
        fric = bm.summary.overall_friction_pct,
        avg_tok = fmt_tok_short(bm.summary.avg_tokens_per_task),
        tasks = bm.summary.total_tasks,
        sess = bm.summary.total_sessions,
        saved = fmt_tok_short(bm.summary.total_tokens_saved),
        usd = bm.summary.est_usd_saved,
        wo_cnt = bm.summary.local_work_orders,
        turn0 = fmt_tok_short(diet.total_turn0_tax_tokens),
        obese = diet.obese_sessions.len(),
        glance_li = glance_li,
        quadrant_svg = quadrant_svg,
        daily_svg = daily_svg,
        prov_rows = prov_rows,
        local_rows = local_rows,
        work_cards = work_cards,
        fric_cards = fric_cards,
        rule_cards = rule_cards,
        tips_html = tips_html,
        horizon_html = horizon_html
    )
}

fn build_quadrant_svg(points: &[QuadrantPoint]) -> String {
    let max_tok = points
        .iter()
        .map(|p| p.avg_tokens_per_task)
        .max()
        .unwrap_or(100_000)
        .max(20_000) as f64;
    let mut dots = String::new();
    for p in points {
        let x = 44.0 + ((p.avg_tokens_per_task as f64 / max_tok).clamp(0.0, 1.0)) * 340.0;
        let y = 186.0 - ((p.quality_score / 100.0).clamp(0.0, 1.0)) * 160.0;
        let color = match p.provider.as_str() {
            "claude" => "#c96442",
            "codex" => "#10a37f",
            "gemini" => "#2563eb",
            _ => "#7c3aed",
        };
        let (lx, ly, anchor) = if x > 320.0 {
            (x - 10.0, if y < 48.0 { y + 15.0 } else { y + 3.5 }, "end")
        } else if y < 48.0 {
            (x + 10.0, y + 16.0, "start")
        } else {
            (x + 10.0, y + 3.5, "start")
        };
        dots.push_str(&format!(
            "<circle cx='{x:.1}' cy='{y:.1}' r='7' fill='{color}' fill-opacity='0.88' stroke='#fff' stroke-width='2'/><text x='{lx:.1}' y='{ly:.1}' text-anchor='{anchor}' font-size='10.5' font-weight='600' fill='#1d1d1f'>{}</text>",
            esc(&p.label),
        ));
    }
    format!(
        "<svg viewBox='0 0 420 212' width='100%' style='display:block'>\
         <rect x='44' y='26' width='170' height='80' rx='8' fill='#eaf7ee' fill-opacity='0.75'/>\
         <text x='52' y='40' font-size='9.5' font-weight='600' fill='#1e8e3e'>Zona Ideal (Alta Qualidade · Enxuto)</text>\
         <line x1='44' y1='186' x2='396' y2='186' stroke='#d2d2d7'/>\
         <line x1='44' y1='26' x2='44' y2='186' stroke='#d2d2d7'/>\
         <line x1='44' y1='106' x2='396' y2='106' stroke='#e5e5ea' stroke-dasharray='3,3'/>\
         <text x='12' y='32' font-size='9.5' fill='#86868b'>100</text>\
         <text x='18' y='110' font-size='9.5' fill='#86868b'>50</text>\
         <text x='24' y='189' font-size='9.5' fill='#86868b'>0</text>\
         <text x='44' y='204' font-size='9.5' fill='#86868b'>0 tok/tarefa</text>\
         <text x='330' y='204' font-size='9.5' fill='#86868b'>{}</text>\
         {dots}</svg>",
        fmt_tok_short(max_tok as u64)
    )
}

fn build_daily_bars_svg(series: &[DailyTrendPoint]) -> String {
    if series.is_empty() {
        return "<div class='sub'>Sem histórico diário ainda.</div>".into();
    }
    let max_v = series
        .iter()
        .map(|d| (d.claude_tokens + d.codex_tokens + d.gemini_tokens).max(d.saved_tokens))
        .max()
        .unwrap_or(1)
        .max(1) as f64;
    let n = series.len().max(1) as f64;
    let slot = 352.0 / n;
    let bw = (slot * 0.56).clamp(6.0, 26.0);
    let mut bars = String::new();
    for (i, d) in series.iter().enumerate() {
        let tot = d.claude_tokens + d.codex_tokens + d.gemini_tokens;
        let h = ((tot as f64 / max_v) * 145.0).max(if tot > 0 { 3.0 } else { 0.0 });
        let x = 36.0 + (i as f64) * slot + (slot - bw) / 2.0;
        let y = 175.0 - h;
        let sh = ((d.saved_tokens as f64 / max_v) * 145.0).min(145.0);
        bars.push_str(&format!(
            "<rect x='{x:.1}' y='{y:.1}' width='{bw:.1}' height='{h:.1}' rx='4' fill='#0071e3' fill-opacity='0.82'/>"
        ));
        if sh > 1.0 {
            bars.push_str(&format!(
                "<rect x='{x:.1}' y='{sy:.1}' width='{bw:.1}' height='{sh:.1}' rx='4' fill='#1e8e3e'/>",
                sy = 175.0 - sh
            ));
        }
        let lbl = d.day.get(5..10).unwrap_or(&d.day);
        if series.len() <= 10 || i % 2 == 0 {
            bars.push_str(&format!(
                "<text x='{tx:.1}' y='194' text-anchor='middle' font-size='9' fill='#86868b'>{lbl}</text>",
                tx = x + bw / 2.0
            ));
        }
    }
    format!(
        "<svg viewBox='0 0 420 208' width='100%' style='display:block'>\
         <line x1='32' y1='175' x2='396' y2='175' stroke='#d2d2d7'/>\
         {bars}\
         <circle cx='44' cy='14' r='4' fill='#0071e3'/><text x='52' y='17' font-size='9.5' fill='#515154'>Tokens faturáveis</text>\
         <circle cx='152' cy='14' r='4' fill='#1e8e3e'/><text x='160' y='17' font-size='9.5' fill='#515154'>Poupados no PC</text>\
         </svg>"
    )
}

// ============================================================================
// HELPERS
// ============================================================================

fn category_label_pt(cat: &str) -> &'static str {
    match cat {
        "feature" => "Features",
        "tests" => "Testes",
        "refactor" => "Refatoração",
        "bugfix" => "Correções",
        "script" => "Scripts",
        "docs" => "Docs",
        _ => "Geral",
    }
}

fn short_model_label(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower == "peer:gemini" || lower == "local:peer:gemini" {
        return "Antigravity (peer)".to_string();
    }
    if lower == "peer:codex" || lower == "local:peer:codex" {
        return "Codex (peer)".to_string();
    }
    if lower == "peer:claude" || lower == "local:peer:claude" {
        return "Claude (peer)".to_string();
    }
    // Strip `local:` wrapper and trailing hex fingerprint (`:<8+ hex chars>`)
    let no_local = trimmed
        .strip_prefix("local:")
        .or_else(|| trimmed.strip_prefix("LOCAL:"))
        .unwrap_or(trimmed);
    let no_hex = match no_local.rsplit_once(':') {
        Some((head, tail))
            if tail.len() >= 8 && tail.chars().all(|c| c.is_ascii_hexdigit()) =>
        {
            head
        }
        _ => no_local,
    };
    let no_hf = no_hex
        .strip_prefix("hf:")
        .or_else(|| no_hex.strip_prefix("HF:"))
        .unwrap_or(no_hex);
    let base = no_hf.rsplit(['/', '\\']).next().unwrap_or(no_hf);
    let clean = base.trim_end_matches(".gguf").trim();
    let clean_low = clean.to_ascii_lowercase();
    if clean_low.contains("fable-5") {
        // Preserve distinct quant variants (e.g. IQ2_XXS vs Q4_K_M, dash or underscore delimited) so separate Fable-5 quantizations never collide!
        let quant = clean
            .split(|c: char| matches!(c, '-' | ' ' | '.'))
            .flat_map(|seg| {
                // Also handle `5_Q4_K_M` / `fable_5_IQ2_XXS` where quant follows an underscore
                let up = seg.to_ascii_uppercase();
                if (up.starts_with("IQ") && up.len() >= 3 && up.as_bytes()[2].is_ascii_digit())
                    || (up.starts_with('Q') && up.len() >= 2 && up.as_bytes()[1].is_ascii_digit())
                {
                    vec![up]
                } else if let Some(idx) = up.find("_IQ").or_else(|| up.find("_Q")) {
                    let tail = &up[idx + 1..];
                    if (tail.starts_with("IQ") && tail.len() >= 3 && tail.as_bytes()[2].is_ascii_digit())
                        || (tail.starts_with('Q') && tail.len() >= 2 && tail.as_bytes()[1].is_ascii_digit())
                    {
                        vec![tail.to_string()]
                    } else {
                        vec![]
                    }
                } else {
                    vec![]
                }
            })
            .next();
        match quant {
            Some(q) => format!("Qwen4-35B Fable-5 ({q})"),
            None => "Qwen4-35B Fable-5".to_string(),
        }
    } else if clean_low == "equinox-deterministic" {
        "Motor Determinístico".to_string()
    } else if let Some(q) = clean_low.strip_prefix("source-").or_else(|| clean_low.strip_prefix("source_")) {
        format!("Local ({})", q.to_ascii_uppercase())
    } else {
        clean.to_string()
    }
}

fn fmt_tok_short(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn file_mtime_utc(path: &Path) -> Option<DateTime<Utc>> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    Some(DateTime::<Utc>::from(modified))
}

fn extract_text_preview(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|i| i.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

fn infer_project_from_line(line: &str) -> Option<String> {
    let norm = line.replace("\\\\", "/").replace('\\', "/");
    for marker in ["d:/Dev/", "D:/Dev/", "c:/laragon/www/", "C:/laragon/www/"] {
        if let Some(idx) = norm.find(marker) {
            let rest = &norm[idx + marker.len()..];
            let segs: Vec<&str> = rest
                .split(['/', '"', '\'', ' ', ',', ')', '}'])
                .filter(|s| !s.is_empty())
                .collect();
            if marker.to_ascii_lowercase().contains("laragon") {
                return segs.first().map(|s| s.to_string());
            }
            if segs.len() >= 2 {
                return Some(segs[1].to_string());
            } else if let Some(first) = segs.first() {
                return Some((*first).to_string());
            }
        }
    }
    None
}

// ============================================================================
// 5. v3.0: 5-HOUR ROLLING QUOTA RADAR (ccusage-style) & SESSION WATERFALL X-RAY
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaRadarItem {
    pub provider: String,
    pub label: String,
    pub five_hour_tokens: u64,
    pub five_hour_cap: u64,
    pub usage_pct: f64,
    pub burn_rate_per_hour: u64,
    pub eta_minutes_to_limit: Option<u64>,
    pub status: String, // "calm" | "warm" | "hot" | "critical"
    pub recommended_switch: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaRadarReport {
    pub updated_at: String,
    pub items: Vec<QuotaRadarItem>,
    pub coolest_provider: String,
    #[serde(default)]
    pub coolest_provider_id: String,
    pub advice_pt: String,
}

pub fn compute_quota_radar(db: &Db, cfg: &EquinoxConfig) -> QuotaRadarReport {
    let bm = compute_benchmark_report(db, 1, None);
    let mut items = Vec::new();
    for p in &bm.providers {
        let cap = match p.provider.as_str() {
            "claude" => cfg.routing.five_hour_cap_claude.max(500_000),
            "codex" => cfg.routing.five_hour_cap_codex.max(500_000),
            _ => cfg.routing.five_hour_cap_gemini.max(2_000_000),
        };
        let burn = p.five_hour_burn_tokens;
        let usage_pct = round1(((burn as f64 / cap as f64) * 100.0).min(100.0));
        // Estimate burn velocity assuming active work spread across ~2.5h of the 5h window
        let burn_per_hr = if burn > 0 { (burn as f64 / 2.5) as u64 } else { 0 };
        let eta_mins = if burn >= cap {
            Some(0)
        } else if burn_per_hr > 50_000 {
            let rem = cap.saturating_sub(burn) as f64;
            Some(((rem / burn_per_hr as f64) * 60.0).round() as u64)
        } else {
            None
        };
        let status = if usage_pct >= 85.0 {
            "critical"
        } else if usage_pct >= 65.0 {
            "hot"
        } else if usage_pct >= 35.0 {
            "warm"
        } else {
            "calm"
        };
        items.push(QuotaRadarItem {
            provider: p.provider.clone(),
            label: p.label.clone(),
            five_hour_tokens: burn,
            five_hour_cap: cap,
            usage_pct,
            burn_rate_per_hour: burn_per_hr,
            eta_minutes_to_limit: eta_mins,
            status: status.to_string(),
            recommended_switch: None,
        });
    }

    let (coolest_id, coolest) = items
        .iter()
        .min_by(|a, b| a.usage_pct.partial_cmp(&b.usage_pct).unwrap_or(std::cmp::Ordering::Equal))
        .map(|i| (i.provider.clone(), i.label.clone()))
        .unwrap_or_else(|| ("codex".into(), "Codex".into()));

    for item in &mut items {
        if item.usage_pct >= 65.0 && item.label != coolest {
            item.recommended_switch = Some(coolest.clone());
        }
    }

    let hottest = items
        .iter()
        .max_by(|a, b| a.usage_pct.partial_cmp(&b.usage_pct).unwrap_or(std::cmp::Ordering::Equal));
    let advice_pt = match hottest {
        Some(h) if h.usage_pct >= 80.0 => format!(
            "{} está em {:.0}% do bloco de 5h — desvie tarefas pesadas para {} (mais folga agora) e use `equinox_compress_context` + Filtro RTK.",
            h.label, h.usage_pct, coolest
        ),
        Some(h) if h.usage_pct >= 55.0 => format!(
            "{} em {:.0}% da janela 5h. Ritmo sob controle; {} está mais livre para paralelizar.",
            h.label, h.usage_pct, coolest
        ),
        _ => format!(
            "Todas as 3 assinaturas com folga confortável no bloco 5h ({} com menor uso atual).",
            coolest
        ),
    };

    QuotaRadarReport {
        updated_at: Utc::now().to_rfc3339(),
        items,
        coolest_provider: coolest,
        coolest_provider_id: coolest_id,
        advice_pt,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaterfallTurn {
    pub turn_no: usize,
    pub label: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub delta_tokens: u64,
    pub cumulative_context: u64,
    pub tools: Vec<String>,
    pub had_error: bool,
    pub is_spike: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionWaterfallReport {
    pub provider: String,
    pub session_id: String,
    pub peak_context_tokens: u64,
    pub total_turns: usize,
    pub spike_turn: Option<usize>,
    pub culprit_summary: String,
    pub turns: Vec<WaterfallTurn>,
}

pub fn compute_session_waterfall(provider: &str, session_id: &str) -> Result<SessionWaterfallReport> {
    let pid = provider.trim().to_ascii_lowercase();
    let Some(home) = dirs::home_dir() else {
        anyhow::bail!("Home dir indisponível");
    };

    let mut turns: Vec<WaterfallTurn> = Vec::new();
    if pid == "claude" {
        let root = home.join(".claude").join("projects");
        let target = WalkDir::new(&root)
            .into_iter()
            .flatten()
            .find(|e| {
                e.path().is_file()
                    && e.path()
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .map(|s| s == session_id)
                        .unwrap_or(false)
            })
            .map(|e| e.into_path());
        if let Some(path) = target {
            if let Ok(file) = File::open(&path) {
                let reader = BufReader::new(file);
                let mut prev_ctx = 0u64;
                let mut pending_tools: Vec<String> = Vec::new();
                let mut pending_err = false;
                let mut turn_no = 0usize;
                for line in reader.lines().map_while(Result::ok) {
                    let Ok(v) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if let Some(arr) = v.pointer("/message/content").and_then(|c| c.as_array()) {
                        for block in arr {
                            if block.get("type").and_then(|t| t.as_str()) == Some("tool_use") {
                                if let Some(n) = block.get("name").and_then(|s| s.as_str()) {
                                    if !pending_tools.contains(&n.to_string()) {
                                        pending_tools.push(n.to_string());
                                    }
                                }
                            }
                            if block.get("is_error").and_then(|b| b.as_bool()) == Some(true) {
                                pending_err = true;
                            }
                        }
                    }
                    if let Some(u) = v.pointer("/message/usage") {
                        let inp = u.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                        let cw = u.get("cache_creation_input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                        let cr = u.get("cache_read_input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                        let out = u.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                        let ctx = inp + cw + cr;
                        if ctx == 0 && out == 0 {
                            continue;
                        }
                        turn_no += 1;
                        let delta = ctx.saturating_sub(prev_ctx);
                        let label = if pending_tools.is_empty() {
                            format!("Turno #{turn_no}")
                        } else {
                            format!("#{turn_no} · {}", pending_tools.iter().take(2).cloned().collect::<Vec<_>>().join(", "))
                        };
                        turns.push(WaterfallTurn {
                            turn_no,
                            label,
                            input_tokens: inp + cw,
                            output_tokens: out,
                            delta_tokens: delta,
                            cumulative_context: ctx,
                            tools: std::mem::take(&mut pending_tools),
                            had_error: pending_err,
                            is_spike: false,
                        });
                        prev_ctx = ctx;
                        pending_err = false;
                    }
                }
            }
        }
    } else if pid == "codex" {
        let root = home.join(".codex").join("sessions");
        let target = WalkDir::new(&root)
            .into_iter()
            .flatten()
            .find(|e| {
                e.path().is_file()
                    && e.path()
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .map(|s| s.contains(session_id))
                        .unwrap_or(false)
            })
            .map(|e| e.into_path());
        if let Some(path) = target {
            if let Ok(file) = File::open(&path) {
                let reader = BufReader::new(file);
                let mut prev_ctx = 0u64;
                let mut pending_tools: Vec<String> = Vec::new();
                let mut pending_err = false;
                let mut turn_no = 0usize;
                for line in reader.lines().map_while(Result::ok) {
                    let Ok(v) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if v.pointer("/payload/type").and_then(|s| s.as_str()) == Some("function_call") {
                        if let Some(n) = v.pointer("/payload/name").and_then(|s| s.as_str()) {
                            if !pending_tools.contains(&n.to_string()) {
                                pending_tools.push(n.to_string());
                            }
                        }
                    }
                    if v.pointer("/payload/type").and_then(|s| s.as_str()) == Some("function_call_output") {
                        if let Some(out) = v.pointer("/payload/output").and_then(|s| s.as_str()) {
                            if out.contains("Exit code: 1") || out.contains("error") {
                                pending_err = true;
                            }
                        }
                    }
                    if v.pointer("/payload/type").and_then(|s| s.as_str()) == Some("token_count") {
                        if let Some(last) = v.pointer("/payload/info/last_token_usage") {
                            let inp = last.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                            let out = last.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                            if inp == 0 && out == 0 {
                                continue;
                            }
                            turn_no += 1;
                            let delta = inp.saturating_sub(prev_ctx);
                            let label = if pending_tools.is_empty() {
                                format!("Turno #{turn_no}")
                            } else {
                                format!("#{turn_no} · {}", pending_tools.iter().take(2).cloned().collect::<Vec<_>>().join(", "))
                            };
                            turns.push(WaterfallTurn {
                                turn_no,
                                label,
                                input_tokens: inp,
                                output_tokens: out,
                                delta_tokens: delta,
                                cumulative_context: inp,
                                tools: std::mem::take(&mut pending_tools),
                                had_error: pending_err,
                                is_spike: false,
                            });
                            prev_ctx = inp;
                            pending_err = false;
                        }
                    }
                }
            }
        }
    } else if pid == "gemini" || pid == "antigravity" {
        let brain_dir = home.join(".gemini").join("antigravity").join("brain");
        let direct = brain_dir
            .join(session_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        let target = if direct.is_file() {
            Some(direct)
        } else {
            std::fs::read_dir(&brain_dir)
                .ok()
                .and_then(|rd| {
                    rd.flatten().find_map(|entry| {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if name.starts_with(session_id) || session_id.starts_with(&name) {
                            let p = entry
                                .path()
                                .join(".system_generated")
                                .join("logs")
                                .join("transcript.jsonl");
                            if p.is_file() { Some(p) } else { None }
                        } else {
                            None
                        }
                    })
                })
        };
        if let Some(path) = target {
            if let Ok(file) = File::open(&path) {
                let reader = BufReader::new(file);
                let mut prev_ctx = 0u64;
                let mut turn_no = 0usize;
                let mut pending_err = false;
                for line in reader.lines().map_while(Result::ok) {
                    let Ok(v) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if v.get("exit_code").and_then(|x| x.as_i64()).map(|c| c != 0).unwrap_or(false)
                        || v.get("status").and_then(|x| x.as_str()) == Some("ERROR")
                    {
                        pending_err = true;
                    }
                    if v.get("type").and_then(|t| t.as_str()) == Some("PLANNER_RESPONSE") {
                        let inp = v.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                        let cr = v.get("cache_read_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                        let out = v.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                        let ctx = inp + cr;
                        if ctx == 0 && out == 0 {
                            continue;
                        }
                        let mut tools_used: Vec<String> = Vec::new();
                        if let Some(arr) = v.get("tool_calls").and_then(|t| t.as_array()) {
                            for tc in arr {
                                if let Some(n) = tc.get("name").and_then(|s| s.as_str()) {
                                    if !tools_used.contains(&n.to_string()) {
                                        tools_used.push(n.to_string());
                                    }
                                }
                            }
                        }
                        turn_no += 1;
                        let delta = ctx.saturating_sub(prev_ctx);
                        let label = if tools_used.is_empty() {
                            format!("Turno #{turn_no}")
                        } else {
                            format!(
                                "#{turn_no} · {}",
                                tools_used.iter().take(2).cloned().collect::<Vec<_>>().join(", ")
                            )
                        };
                        turns.push(WaterfallTurn {
                            turn_no,
                            label,
                            input_tokens: inp,
                            output_tokens: out,
                            delta_tokens: delta,
                            cumulative_context: ctx,
                            tools: tools_used,
                            had_error: pending_err,
                            is_spike: false,
                        });
                        prev_ctx = ctx;
                        pending_err = false;
                    }
                }
            }
        }
    }

    // Downsample if > 48 turns keeping spike turns
    let mut peak = 0u64;
    let mut max_delta = 0u64;
    let mut spike_idx: Option<usize> = None;
    for (idx, t) in turns.iter().enumerate() {
        peak = peak.max(t.cumulative_context);
        if idx > 0 && t.delta_tokens > max_delta {
            max_delta = t.delta_tokens;
            spike_idx = Some(idx);
        }
    }
    if let Some(si) = spike_idx {
        if max_delta >= 12_000 {
            turns[si].is_spike = true;
        }
    }

    let culprit_summary = if let Some(si) = spike_idx {
        let t = &turns[si];
        let tools_s = if t.tools.is_empty() {
            "leitura/mensagem longa".to_string()
        } else {
            t.tools.join(", ")
        };
        format!(
            "Maior salto no Turno #{}: +{} tokens ({}) elevando o contexto para {}.",
            t.turn_no,
            fmt_tok_short(t.delta_tokens),
            tools_s,
            fmt_tok_short(t.cumulative_context)
        )
    } else if turns.is_empty() {
        "Sessão sem log granular de turnos (ex.: protobuf compactado do Antigravity ou arquivo movido).".to_string()
    } else {
        format!("Crescimento gradual até pico de {} em {} turnos.", fmt_tok_short(peak), turns.len())
    };

    // Keep last 40 turns + spike turn if very long
    if turns.len() > 40 {
        let step = (turns.len() / 36).max(1);
        turns = turns
            .into_iter()
            .enumerate()
            .filter(|(i, t)| t.is_spike || *i == 0 || i % step == 0)
            .map(|(_, t)| t)
            .collect();
    }

    Ok(SessionWaterfallReport {
        provider: pid,
        session_id: session_id.to_string(),
        peak_context_tokens: peak,
        total_turns: turns.len(),
        spike_turn: spike_idx.map(|i| i + 1),
        culprit_summary,
        turns,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontier_quality_score_rewards_low_error_high_cache_and_penalizes_friction() {
        let clean = compute_frontier_quality_score(80_000, 320_000, 4, 20, 0, 0, true);
        let rough = compute_frontier_quality_score(2_000_000, 100_000, 2, 20, 10, 2, false);
        assert!(clean >= 85, "expected clean session >= 85, got {clean}");
        assert!(rough <= 40, "expected rough session <= 40, got {rough}");
    }

    #[test]
    fn standalone_html_report_renders_svgs_tables_and_escaped_text() {
        let bm = BenchmarkReport {
            window_days: 7,
            category_filter: "all".into(),
            updated_at: Utc::now().to_rfc3339(),
            summary: BenchmarkSummary {
                ecosystem_quality_score: 88.5,
                avg_tokens_per_task: 42_000,
                total_tasks: 20,
                total_sessions: 5,
                total_billable_tokens: 840_000,
                total_tokens_saved: 320_000,
                work_order_tokens_saved: 320_000,
                mcp_context_tokens_saved: 0,
                est_usd_saved: 2.1,
                overall_savings_pct: 27.6,
                overall_friction_pct: 5.0,
                local_work_orders: 4,
                local_avg_quality: 84.0,
            },
            providers: vec![ProviderBenchmark {
                provider: "claude".into(),
                label: "Claude".into(),
                top_model: Some("claude-opus-4-6".into()),
                sessions_count: 5,
                tasks_count: 20,
                billable_tokens: 840_000,
                cache_read_tokens: 4_000_000,
                avg_tokens_per_task: 42_000,
                cache_hit_pct: 82.6,
                tool_calls: 100,
                tool_errors: 2,
                tool_error_rate_pct: 2.0,
                friction_loops: 1,
                friction_rate_pct: 5.0,
                quality_score: 88.5,
                tokens_saved: 320_000,
                est_usd_saved: 2.1,
                five_hour_burn_tokens: 120_000,
                work_orders_offloaded: 4,
                hook_redirects: 3,
            }],
            local_models: vec![],
            quadrant_points: vec![QuadrantPoint {
                id: "claude".into(),
                label: "Claude".into(),
                kind: "frontier".into(),
                provider: "claude".into(),
                avg_tokens_per_task: 42_000,
                quality_score: 88.5,
                tasks_count: 20,
            }],
            daily_series: vec![DailyTrendPoint {
                day: "2026-12-14".into(),
                claude_tokens: 840_000,
                codex_tokens: 0,
                gemini_tokens: 0,
                saved_tokens: 320_000,
                tasks_count: 20,
                work_orders: 4,
                avg_quality: 88.5,
            }],
            projects: vec![],
            categories: vec![],
        };
        let diet = ContextDietAudit {
            audited_at: Utc::now().to_rfc3339(),
            total_turn0_tax_tokens: 18_500,
            providers: vec![],
            obese_sessions: vec![],
            five_hour_burn_total: 120_000,
            top_recommendation: "Desative MCPs ociosos".into(),
        };
        let narr = build_deterministic_narrative(&bm, &diet);
        let full = FullInsightReport {
            id: "ins_test".into(),
            window_days: 7,
            generated_by_model: "gpt-oss:20b".into(),
            trigger_source: "manual".into(),
            created_at: Utc::now().to_rfc3339(),
            html_path: None,
            benchmark: bm,
            context_diet: diet,
            narrative: narr,
        };
        let html = render_insights_html(&full);
        assert!(html.contains("<!doctype html>"));
        assert!(html.contains("<svg"));
        assert!(html.contains("Zona Ideal"));
        assert!(html.contains("copyRule("));
    }

    #[test]
    fn m22_03_and_l22_02_unknown_git_state_never_suppressed_and_case_sensitive_leases_enforced() {
        let dir = std::env::temp_dir().join(format!("eq_c23_ins_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("ins.db")).unwrap();
        let now = Utc::now();
        let repo_str = dir.to_string_lossy().to_string();
        let repo_key_cs = crate::config::canonical_repo_key_with_case(&repo_str, false);

        let make_session = |id: &str, prov: &str, dirty: Vec<&str>, git_err: Option<&str>| telemetry::LiveSession {
            id: id.into(),
            provider: prov.into(),
            session_id: id.into(),
            source_path: format!("/tmp/{id}.jsonl"),
            project: "Demo".into(),
            repo_path: Some(repo_str.clone()),
            is_worktree: false,
            git_branch: Some("main".into()),
            git_head: None,
            dirty_files_count: dirty.len(),
            dirty_files_preview: dirty.iter().map(|s| (*s).to_string()).collect(),
            dirty_files_all: dirty.iter().map(|s| (*s).to_string()).collect(),
            git_discovery_error: git_err.map(String::from),
            title: "Work".into(),
            recent_user_goal: "implement feature".into(),
            last_summary: "editing".into(),
            model: None,
            billable_tokens: 1000,
            output_tokens: 200,
            cache_tokens: 0,
            last_active_at: now.to_rfc3339(),
            is_active_now: true,
            is_read_only: false,
        };

        // 1. Unknown Git state + active mission MUST NOT suppress collision alert, AND still records coordination!
        db.insert_mission(&crate::db::Mission {
            id: "mis_c23".into(),
            title: "Active Mission".into(),
            objective: "Coordinate".into(),
            repo_path: repo_str.clone(),
            status: "active".into(),
            created_at: now.to_rfc3339(),
            updated_at: now.to_rfc3339(),
        })
        .unwrap();
        let unknown_sessions = vec![
            make_session("s1", "claude", vec![], Some("git status failed")),
            make_session("s2", "codex", vec![], Some("git status failed")),
        ];
        let r_mission = compute_attention_radar_for_sessions(&db, &unknown_sessions, now, Some(false));
        assert_eq!(
            r_mission.collisions.len(),
            1,
            "Active mission MUST NOT suppress collision alert when Git state is unknown!"
        );
        assert!(
            r_mission.coordinated_repos.contains(&repo_key_cs),
            "Coordination status must still be preserved separately!"
        );
        assert!(
            r_mission.collisions[0].git_status_unavailable,
            "Structured git_status_unavailable flag must be true!"
        );
        assert!(
            r_mission.collisions[0].coordination_recorded,
            "Structured coordination_recorded flag must be true!"
        );
        assert!(
            r_mission.collisions[0].dirty_files_preview.is_empty(),
            "M24-03: Warning prose MUST NEVER leak into structured dirty_files_preview!"
        );

        // 2. Unknown Git state + explicit structured coordination message (no mission) MUST NOT suppress collision alert!
        db.delete_mission("mis_c23").unwrap();
        db.insert_agent_message(&crate::db::AgentMessage {
            id: "msg_c23".into(),
            thread_id: "thr_c23".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: repo_str.clone(),
            subject: "Coordenação de escopo".into(),
            body: "Vamos dividir a frente e arquivos reservados".into(),
            kind: crate::db::AgentMessageKind::Coordination,
            session_outcome: None,
            status: "unread".into(),
            created_at: now.to_rfc3339(),
        })
        .unwrap();
        let r_msg = compute_attention_radar_for_sessions(&db, &unknown_sessions, now, Some(false));
        assert_eq!(
            r_msg.collisions.len(),
            1,
            "Participant coordination message MUST NOT suppress collision alert when Git state is unknown!"
        );
        assert!(r_msg.coordinated_repos.contains(&repo_key_cs));
        assert!(r_msg.collisions[0].git_status_unavailable);
        assert!(r_msg.collisions[0].coordination_recorded);

        // 3. Known Git state + case-sensitive literal lease `src/A.ts` MUST NOT cover distinct dirty `src/a.ts`!
        let db_case = Db::open(&dir.join("ins_case.db")).unwrap();
        db_case
            .insert_file_lease(&crate::db::AgentFileLease {
                id: "lse_case".into(),
                repo_path: repo_str.clone(),
                file_pattern: "src/A.ts".into(),
                is_literal: true,
                holder_provider: "claude".into(),
                holder_session: "s1".into(),
                reason: "edit A".into(),
                expires_at: (now + Duration::minutes(15)).to_rfc3339(),
                created_at: now.to_rfc3339(),
            })
            .unwrap();
        let case_sessions = vec![
            make_session("s1", "claude", vec!["src/a.ts"], None),
            make_session("s2", "codex", vec!["src/a.ts"], None),
        ];
        let r_cs = compute_attention_radar_for_sessions(&db_case, &case_sessions, now, Some(false));
        assert_eq!(
            r_cs.collisions.len(),
            1,
            "On case-sensitive filesystem, literal lease `src/A.ts` MUST NOT satisfy collision coverage for `src/a.ts`!"
        );
        let r_ci = compute_attention_radar_for_sessions(&db_case, &case_sessions, now, Some(true));
        assert!(
            r_ci.collisions.is_empty(),
            "On case-insensitive filesystem, literal lease `src/A.ts` covers `src/a.ts`"
        );

        // 4. L23-01 + M24-03: Mixed Git discovery results (one known-dirty session + one unknown-Git session)
        // MUST preserve real dirty filenames ONLY in `dirty_files_preview` AND set structured
        // `git_status_unavailable = true` in BOTH participant orders!
        let s_known = make_session("sm1", "claude", vec!["src/main.rs"], None);
        let s_unknown = make_session("sm2", "codex", vec![], Some("git status timed out"));
        for ordered in [
            vec![s_known.clone(), s_unknown.clone()],
            vec![s_unknown.clone(), s_known.clone()],
        ] {
            let r_mix = compute_attention_radar_for_sessions(&db, &ordered, now, Some(false));
            assert_eq!(r_mix.collisions.len(), 1);
            assert_eq!(
                r_mix.collisions[0].dirty_files_preview,
                vec!["src/main.rs".to_string()],
                "M24-03: dirty_files_preview must hold ONLY real paths (zero prose) in BOTH orders!"
            );
            assert!(
                r_mix.collisions[0].git_status_unavailable,
                "Structured git_status_unavailable must be true in BOTH participant orders!"
            );
            assert!(r_mix.collisions[0].coordination_recorded);
        }

        // 5. M24-04: Lease coverage MUST inspect ALL participants' dirty files regardless of order!
        let db_m24_04 = Db::open(&dir.join("ins_m24_04.db")).unwrap();
        db_m24_04
            .insert_file_lease(&crate::db::AgentFileLease {
                id: "lse_a".into(),
                repo_path: repo_str.clone(),
                file_pattern: "a.rs".into(),
                is_literal: true,
                holder_provider: "claude".into(),
                holder_session: "s1".into(),
                reason: "edit a".into(),
                expires_at: (now + Duration::minutes(15)).to_rfc3339(),
                created_at: now.to_rfc3339(),
            })
            .unwrap();
        let s_only_a = make_session("oa", "claude", vec!["a.rs"], None);
        let s_a_and_b = make_session("ab", "codex", vec!["a.rs", "b.rs"], None);
        for ordered in [
            vec![s_only_a.clone(), s_a_and_b.clone()],
            vec![s_a_and_b.clone(), s_only_a.clone()],
        ] {
            let r_cov = compute_attention_radar_for_sessions(&db_m24_04, &ordered, now, Some(false));
            assert_eq!(
                r_cov.collisions.len(),
                1,
                "M24-04: Uncovered `b.rs` in second participant MUST NOT be suppressed in EITHER order!"
            );
            assert!(
                r_cov.collisions[0].partial_lease_coverage,
                "L25-02: Collision with existing lease on `a.rs` and uncovered `b.rs` MUST report partial_lease_coverage = true!"
            );
        }

        // 6. L23-02 + M24-02 + M26-01..02 + M27-01..02 + M27-04: Strict exact-case absolute
        // checkout-root attribution, zero basename suppression, typed AgentMessageKind, and
        // authoritative `LiveSession.is_read_only` exclusion!
        let make_checkout_pair = |proj: &str, path: &str, prefix: &str| {
            let mut s1 = make_session(&format!("{prefix}1"), "claude", vec!["src/x.rs"], None);
            s1.project = proj.into();
            s1.repo_path = Some(path.into());
            let mut s2 = make_session(&format!("{prefix}2"), "codex", vec!["src/x.rs"], None);
            s2.project = proj.into();
            s2.repo_path = Some(path.into());
            (s1, s2)
        };
        let (eu1, eu2) = make_checkout_pair("Example", "/projects/Example", "eu");
        let (el1, el2) = make_checkout_pair("example", "/projects/example", "el");
        let both_checkouts = vec![eu1.clone(), eu2.clone(), el1.clone(), el2.clone()];

        // Direction A: explicit structured `Coordination` targeting `/projects/Example` -> credits ONLY `/projects/Example`!
        let db_dir_a = Db::open(&dir.join("ins_m26_dir_a.db")).unwrap();
        db_dir_a
            .insert_agent_message(&crate::db::AgentMessage {
                id: "msg_dir_a".into(),
                thread_id: "thr_a".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: "/projects/Example".into(),
                subject: "Scope split".into(),
                body: "Claude owns backend, Codex owns tests".into(),
                kind: crate::db::AgentMessageKind::Coordination,
                session_outcome: None,
                status: "unread".into(),
                created_at: now.to_rfc3339(),
            })
            .unwrap();
        let r_dir_a = compute_attention_radar_for_sessions(&db_dir_a, &both_checkouts, now, Some(false));
        assert!(r_dir_a.coordinated_repos.contains(&"/projects/Example".to_string()));
        assert!(!r_dir_a.coordinated_repos.contains(&"/projects/example".to_string()));
        assert_eq!(r_dir_a.collisions.len(), 1);
        assert_eq!(r_dir_a.collisions[0].repo_path, "/projects/example");
        assert!(!r_dir_a.collisions[0].partial_lease_coverage);

        // Direction B: explicit structured `Handoff` targeting `/projects/example` -> credits ONLY `/projects/example`!
        let db_dir_b = Db::open(&dir.join("ins_m26_dir_b.db")).unwrap();
        db_dir_b
            .insert_agent_message(&crate::db::AgentMessage {
                id: "msg_dir_b".into(),
                thread_id: "thr_b".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: "/projects/example".into(),
                subject: "Handoff".into(),
                body: "Passing baton for UI polish".into(),
                kind: crate::db::AgentMessageKind::Handoff,
                session_outcome: None,
                status: "unread".into(),
                created_at: now.to_rfc3339(),
            })
            .unwrap();
        let r_dir_b = compute_attention_radar_for_sessions(&db_dir_b, &both_checkouts, now, Some(false));
        assert!(r_dir_b.coordinated_repos.contains(&"/projects/example".to_string()));
        assert!(!r_dir_b.coordinated_repos.contains(&"/projects/Example".to_string()));
        assert_eq!(r_dir_b.collisions.len(), 1);
        assert_eq!(r_dir_b.collisions[0].repo_path, "/projects/Example");

        // M26-01 + M27-01 + M27-02: Basename-only, `"global"` sentinel, relative `./src`,
        // wrong-case paths (even on case-insensitive FS!), parent-alias (`Acme` for `/repos/Acme/web`),
        // and subdirectories (`<git_root>/src`) MUST ALL be rejected!
        let (gl1, gl2) = make_checkout_pair("global", "/repos/global", "gl");
        let (ac1, ac2) = make_checkout_pair("Acme", "/repos/Acme/web", "ac");
        let (eq1, eq2) = make_checkout_pair("Equinox", "D:/Dev/outfight/Equinox", "eq");
        let ci_sessions = vec![gl1, gl2, ac1, ac2, eq1, eq2];
        for (idx, bad_proj) in [
            "global",
            "Acme",
            "Equinox",
            "equinox",
            "./src",
            "../Equinox",
            "D:/Dev/outfight/equinox",
            "D:/Dev/outfight/Equinox/src",
            "/repos/Acme",
            "/repos/global/../global",
            r"\repos\global",
            r"/repos\global",
            r"/repos/global\",
            r"\\?\repos\global",
            " /repos/global",
            "/repos/global ",
        ]
        .iter()
        .enumerate()
        {
            let db_bad = Db::open(&dir.join(format!("ins_m27_01_{idx}.db"))).unwrap();
            db_bad
                .insert_agent_message(&crate::db::AgentMessage {
                    id: format!("msg_bad_{idx}"),
                    thread_id: format!("thr_bad_{idx}"),
                    from_provider: "claude".into(),
                    to_provider: "codex".into(),
                    project: (*bad_proj).into(),
                    subject: "handoff".into(),
                    body: "explicit coordination".into(),
                    kind: crate::db::AgentMessageKind::Coordination,
                    session_outcome: None,
                    status: "unread".into(),
                    created_at: now.to_rfc3339(),
                })
                .unwrap();
            // Exercise BOTH case-insensitive (Some(true)) AND case-sensitive (Some(false))!
            for ci_flag in [Some(true), Some(false)] {
                let r_bad = compute_attention_radar_for_sessions(&db_bad, &ci_sessions, now, ci_flag);
                assert!(
                    r_bad.coordinated_repos.is_empty(),
                    "M27-01/M27-02: Target `{bad_proj}` (ci={ci_flag:?}) MUST NOT suppress any collision!"
                );
                assert_eq!(
                    r_bad.collisions.len(),
                    3,
                    "M27-01/M27-02: Target `{bad_proj}` (ci={ci_flag:?}) MUST keep all 3 collisions active!"
                );
            }
        }

        // Real on-disk Git checkout: exact root path succeeds while `<root>/src` subdir is rejected!
        let real_git = dir.join("RealRepo");
        std::fs::create_dir_all(real_git.join("src")).unwrap();
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&real_git)
                .args(["init", "-q"])
                .output()
                .unwrap()
                .status
                .success()
        );
        let real_git_canon = std::fs::canonicalize(&real_git).unwrap();
        let real_git_str = real_git_canon
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .to_string();
        let real_git_sub = format!("{real_git_str}/src");
        let (rg1, rg2) = make_checkout_pair("RealRepo", &real_git_str, "rg");
        let rg_sessions = vec![rg1, rg2];

        let db_rg_sub = Db::open(&dir.join("ins_m27_rg_sub.db")).unwrap();
        db_rg_sub
            .insert_agent_message(&crate::db::AgentMessage {
                id: "msg_rg_sub".into(),
                thread_id: "thr_rg_sub".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: real_git_sub,
                subject: "coord".into(),
                body: "subdir should fail".into(),
                kind: crate::db::AgentMessageKind::Coordination,
                session_outcome: None,
                status: "unread".into(),
                created_at: now.to_rfc3339(),
            })
            .unwrap();
        let r_rg_sub = compute_attention_radar_for_sessions(&db_rg_sub, &rg_sessions, now, None);
        assert!(r_rg_sub.coordinated_repos.is_empty());
        assert_eq!(r_rg_sub.collisions.len(), 1);

        let db_rg_ok = Db::open(&dir.join("ins_m27_rg_ok.db")).unwrap();
        db_rg_ok
            .insert_agent_message(&crate::db::AgentMessage {
                id: "msg_rg_ok".into(),
                thread_id: "thr_rg_ok".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: real_git_str,
                subject: "coord".into(),
                body: "exact root succeeds".into(),
                kind: crate::db::AgentMessageKind::Coordination,
                session_outcome: None,
                status: "unread".into(),
                created_at: now.to_rfc3339(),
            })
            .unwrap();
        let r_rg_ok = compute_attention_radar_for_sessions(&db_rg_ok, &rg_sessions, now, None);
        assert_eq!(r_rg_ok.coordinated_repos.len(), 1);
        assert!(r_rg_ok.collisions.is_empty());

        // M29-02: Two simultaneously discovered POSIX checkouts differing only by a literal backslash
        // (`/repos/global` vs `/repos\global`) MUST remain completely isolated throughout canonicalization!
        let (px1, px2) = make_checkout_pair("global", "/repos/global", "px");
        let (bs1, bs2) = make_checkout_pair(r"repos\global", r"/repos\global", "bs");
        let posix_dual = vec![px1, px2, bs1, bs2];
        let db_posix_iso = Db::open(&dir.join("ins_m29_02_posix_iso.db")).unwrap();
        db_posix_iso
            .insert_agent_message(&crate::db::AgentMessage {
                id: "msg_posix_bs".into(),
                thread_id: "thr_posix_bs".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: r"/repos\global".into(),
                subject: "coord".into(),
                body: "coordinating backslash checkout only".into(),
                kind: crate::db::AgentMessageKind::Coordination,
                session_outcome: None,
                status: "unread".into(),
                created_at: now.to_rfc3339(),
            })
            .unwrap();
        let r_posix_iso = compute_attention_radar_for_sessions(&db_posix_iso, &posix_dual, now, Some(false));
        assert!(
            r_posix_iso.coordinated_repos.contains(&r"/repos\global".to_string()),
            "M29-02: Backslash checkout `/repos\\global` should receive its own coordination"
        );
        assert!(
            !r_posix_iso.coordinated_repos.contains(&"/repos/global".to_string()),
            "M29-02: Coordination on `/repos\\global` MUST NOT cross-suppress `/repos/global`!"
        );
        assert_eq!(r_posix_iso.collisions.len(), 1);
        assert_eq!(r_posix_iso.collisions[0].repo_path, "/repos/global");

        // M30-01: Two simultaneously active POSIX checkouts differing ONLY by a trailing space
        // (`/repos/global` vs `/repos/global `) MUST keep distinct repository keys so coordination
        // targeting `/repos/global` NEVER suppresses collisions inside `/repos/global `!
        assert_ne!(
            crate::config::canonical_repo_key_with_case("/repos/global", false),
            crate::config::canonical_repo_key_with_case("/repos/global ", false)
        );
        assert_ne!(
            crate::config::canonical_repo_key_with_case("/repos/global", true),
            crate::config::canonical_repo_key_with_case("/repos/global ", true)
        );
        assert_ne!(
            crate::config::canonical_repo_key("/repos/global"),
            crate::config::canonical_repo_key("/repos/global ")
        );
        let (ts_a1, ts_a2) = make_checkout_pair("global", "/repos/global", "tsa");
        let (ts_b1, ts_b2) = make_checkout_pair("global ", "/repos/global ", "tsb");
        let trailing_space_dual = vec![ts_a1, ts_a2, ts_b1, ts_b2];
        let db_ts = Db::open(&dir.join("ins_m30_01_trailing_space.db")).unwrap();
        db_ts
            .insert_agent_message(&crate::db::AgentMessage {
                id: "msg_ts_clean".into(),
                thread_id: "thr_ts_clean".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: "/repos/global".into(),
                subject: "coord".into(),
                body: "coordinating /repos/global only".into(),
                kind: crate::db::AgentMessageKind::Coordination,
                session_outcome: None,
                status: "unread".into(),
                created_at: now.to_rfc3339(),
            })
            .unwrap();
        let r_ts = compute_attention_radar_for_sessions(&db_ts, &trailing_space_dual, now, Some(false));
        assert!(
            r_ts.coordinated_repos.contains(&"/repos/global".to_string()),
            "M30-01: Exact `/repos/global` checkout should remain coordinated"
        );
        assert!(
            !r_ts.coordinated_repos.contains(&"/repos/global ".to_string()),
            "M30-01: Coordination on `/repos/global` MUST NOT suppress `/repos/global `!"
        );
        assert_eq!(
            r_ts.collisions.len(),
            1,
            "M30-01: Uncoordinated `/repos/global ` checkout MUST still surface its collision!"
        );
        assert_eq!(r_ts.collisions[0].repo_path, "/repos/global ");

        // Surrounding-whitespace message targets MUST still be rejected at the validation boundary!
        let db_ts_spoof = Db::open(&dir.join("ins_m30_01_spoof.db")).unwrap();
        db_ts_spoof
            .insert_agent_message(&crate::db::AgentMessage {
                id: "msg_ts_spoof".into(),
                thread_id: "thr_ts_spoof".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: "/repos/global ".into(),
                subject: "coord".into(),
                body: "whitespace padded target rejected".into(),
                kind: crate::db::AgentMessageKind::Coordination,
                session_outcome: None,
                status: "unread".into(),
                created_at: now.to_rfc3339(),
            })
            .unwrap();
        let r_ts_spoof =
            compute_attention_radar_for_sessions(&db_ts_spoof, &trailing_space_dual, now, Some(false));
        assert!(r_ts_spoof.coordinated_repos.is_empty());
        assert_eq!(r_ts_spoof.collisions.len(), 2);

        // M31-01: Mission creation via `orchestrator::create_mission_with_nodes` MUST preserve
        // trailing POSIX whitespace verbatim so an active mission for `/repos/global ` NEVER
        // grants coordination to `/repos/global`!
        let db_msn_ts = Db::open(&dir.join("ins_m31_01_mission_ts.db")).unwrap();
        let (tx_msn, _rx_msn) = tokio::sync::broadcast::channel::<String>(8);
        let created_msn = crate::orchestrator::create_mission_with_nodes(
            &db_msn_ts,
            &tx_msn,
            crate::orchestrator::CreateMissionReq {
                title: "Trailing-space checkout mission".into(),
                objective: "Keep /repos/global isolated from /repos/global ".into(),
                repo_path: "/repos/global ".into(),
                nodes: vec![],
            },
        )
        .unwrap();
        assert_eq!(created_msn.mission.repo_path, "/repos/global ");
        let r_msn_ts =
            compute_attention_radar_for_sessions(&db_msn_ts, &trailing_space_dual, now, Some(false));
        assert!(
            r_msn_ts.coordinated_repos.contains(&"/repos/global ".to_string()),
            "M31-01: Mission on `/repos/global ` should coordinate `/repos/global `"
        );
        assert!(
            !r_msn_ts.coordinated_repos.contains(&"/repos/global".to_string()),
            "M31-01: Mission on `/repos/global ` MUST NOT cross-coordinate `/repos/global`!"
        );
        assert_eq!(r_msn_ts.collisions.len(), 1);
        assert_eq!(r_msn_ts.collisions[0].repo_path, "/repos/global");

        // M26-02: Ordinary `Note` (and parsed legacy `""`) messages MUST NEVER qualify as coordination!
        for (idx, (raw_kind, subj, body)) in [
            ("note", "Question", "Please explain the failing test for /projects/example"),
            ("note", "Changelog", "Prepare release v2.1 notes for /projects/example"),
            ("note", "Bug", "Please explain the failing test in src/lease.rs for /projects/example"),
            ("note", "Docs", "Please explain /projects/example/docs/handoff.md"),
            ("note", "Release", "Please review the release notes for /projects/lease-service."),
            ("note", "Status", "No lease or handoff exists for /projects/example."),
            ("", "Legacy", "handoff lease coordination for /projects/example"),
        ]
        .iter()
        .enumerate()
        {
            let db_ord = Db::open(&dir.join(format!("ins_m26_02_{idx}.db"))).unwrap();
            db_ord
                .insert_agent_message(&crate::db::AgentMessage {
                    id: format!("msg_ord_{idx}"),
                    thread_id: format!("thr_ord_{idx}"),
                    from_provider: "claude".into(),
                    to_provider: "codex".into(),
                    project: "/projects/example".into(),
                    subject: (*subj).into(),
                    body: (*body).into(),
                    kind: crate::db::AgentMessageKind::parse(raw_kind),
                    session_outcome: None,
                    status: "unread".into(),
                    created_at: now.to_rfc3339(),
                })
                .unwrap();
            let r_ord = compute_attention_radar_for_sessions(&db_ord, &both_checkouts, now, Some(false));
            assert!(
                r_ord.coordinated_repos.is_empty(),
                "M26-02: Non-coordination message `{subj}: {body}` MUST NOT qualify as coordination!"
            );
            assert_eq!(
                r_ord.collisions.len(),
                2,
                "M26-02: Non-coordination message `{subj}: {body}` MUST NOT suppress any collision!"
            );
        }

        // M27-04: Free-text titles containing "read-only" (`Update read-only mode in settings`,
        // `Add tests for read-only files`) MUST NOT exclude potential writers; ONLY authoritative
        // structured `is_read_only = true` excludes a session from collision grouping!
        let db_ro = Db::open(&dir.join("ins_m27_04.db")).unwrap();
        let (mut ro_w1, mut ro_w2) = make_checkout_pair("Settings", "/projects/Settings", "row");
        ro_w1.title = "Update read-only mode in settings".into();
        ro_w1.recent_user_goal = "Update read-only mode in settings".into();
        ro_w2.title = "Add tests for read-only files".into();
        ro_w2.recent_user_goal = "Add tests for read-only files".into();
        let r_writers = compute_attention_radar_for_sessions(&db_ro, &[ro_w1.clone(), ro_w2.clone()], now, Some(false));
        assert_eq!(
            r_writers.collisions.len(),
            1,
            "M27-04: Writers mentioning 'read-only' in free text MUST NOT be excluded from collision detection!"
        );
        ro_w2.is_read_only = true;
        let r_auth_ro = compute_attention_radar_for_sessions(&db_ro, &[ro_w1, ro_w2], now, Some(false));
        assert!(
            r_auth_ro.collisions.is_empty(),
            "M27-04: Session with authoritative structured `is_read_only = true` is safely excluded."
        );

        drop(db_posix_iso);
        drop(db_ro);
        drop(db_rg_sub);
        drop(db_rg_ok);
        drop(db_dir_a);
        drop(db_dir_b);
        drop(db_m24_04);
        drop(db);
        drop(db_case);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
