use crate::config::EquinoxConfig;
use crate::db::Db;
use crate::insights::{self, SessionFacet};
use crate::mcp_gateway;
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration as StdDuration, Instant};

/// Single shared blended USD-per-1M-tokens policy used identically across Economics, Benchmarks, and Adaptive ROI.
pub fn blended_provider_usd_per_mtok(provider: &str) -> f64 {
    let low = provider.trim().to_ascii_lowercase();
    if low.contains("claude") {
        7.50
    } else if low.contains("codex") || low.contains("openai") || low.contains("gpt") {
        5.50
    } else if low.contains("gemini") || low.contains("antigravity") {
        4.50
    } else {
        5.50
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EconomicsCacheSig {
    currency: String,
    usd_to_brl_milli: i64,
    claude_cents: i64,
    codex_cents: i64,
    gemini_cents: i64,
    electricity_milli: i64,
    terse_mode: String,
}

impl EconomicsCacheSig {
    fn from_cfg(cfg: &EquinoxConfig) -> Self {
        Self {
            currency: cfg.economics.currency.clone(),
            usd_to_brl_milli: (cfg.economics.usd_to_brl * 1000.0).round() as i64,
            claude_cents: crate::config::usd_cents(cfg.economics.claude_monthly_usd),
            codex_cents: crate::config::usd_cents(cfg.economics.codex_monthly_usd),
            gemini_cents: crate::config::usd_cents(cfg.economics.gemini_monthly_usd),
            electricity_milli: (cfg.economics.electricity_kwh_usd * 1000.0).round() as i64,
            terse_mode: cfg.routing.terse_mode.clone(),
        }
    }
}

fn economics_cache() -> &'static Mutex<HashMap<u32, (Instant, EconomicsCacheSig, EconomicsReport)>> {
    static CACHE: OnceLock<Mutex<HashMap<u32, (Instant, EconomicsCacheSig, EconomicsReport)>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn invalidate_economics_cache() {
    if let Ok(mut g) = economics_cache().lock() {
        g.clear();
    }
}

/// H18-04: Epoch-guarded cached economics computation (60s TTL) so stale scans can NEVER
/// repopulate the inner `economics_cache` after a quota/price invalidation!
pub fn compute_economics_report_cached_with_epoch(
    db: &Db,
    cfg: &EquinoxConfig,
    window_days: u32,
    start_epoch: u64,
) -> EconomicsReport {
    let days = window_days.clamp(1, 90);
    let sig = EconomicsCacheSig::from_cfg(cfg);
    if EquinoxConfig::quota_cache_epoch() == start_epoch {
        if let Ok(g) = economics_cache().lock() {
            if let Some((ts, cached_sig, rep)) = g.get(&days) {
                if ts.elapsed() < StdDuration::from_secs(60) && *cached_sig == sig {
                    return rep.clone();
                }
            }
        }
    }
    let fresh = compute_economics_report(db, cfg, days);
    EquinoxConfig::publish_if_quota_epoch(start_epoch, || {
        if let Ok(mut g) = economics_cache().lock() {
            g.insert(days, (Instant::now(), sig, fresh.clone()));
        }
    });
    fresh
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderEconomics {
    pub provider: String,
    pub label: String,
    pub monthly_plan_usd: f64,
    pub window_plan_usd: f64,
    pub api_equivalent_usd: f64,
    pub projected_30d_api_usd: f64,
    pub roi_multiplier: f64,
    pub input_usd: f64,
    pub cache_read_usd: f64,
    pub output_usd: f64,
    pub cache_savings_usd: f64,
    pub tasks_count: u64,
    pub sessions_count: u64,
    #[serde(default)]
    pub billable_tokens: u64,
    #[serde(default)]
    pub cost_per_1m_usd: f64,
    pub cost_per_task_usd: f64,
    pub top_model: Option<String>,
    /// "great_value" | "balanced" | "underused" | "free"
    pub verdict: String,
    pub advice_pt: String,
    pub advice_en: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectEconomics {
    pub project: String,
    pub api_equivalent_usd: f64,
    pub share_pct: f64,
    pub tasks_count: u64,
    pub sessions_count: u64,
    pub cost_per_task_usd: f64,
    pub top_provider: String,
    pub local_savings_usd: f64,
    #[serde(default)]
    pub is_other_bucket: bool,
    #[serde(default)]
    pub other_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelEconomics {
    pub model: String,
    pub provider: String,
    pub sessions: u64,
    pub tasks: u64,
    pub billable_tokens: u64,
    pub cache_read_tokens: u64,
    pub api_equivalent_usd: f64,
    pub cost_per_task_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyCostPoint {
    pub day: String,
    pub label: String,
    pub claude_usd: f64,
    pub codex_usd: f64,
    pub gemini_usd: f64,
    pub total_usd: f64,
    pub saved_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CostMix {
    pub input_usd: f64,
    pub cache_read_usd: f64,
    pub output_usd: f64,
    pub input_pct: f64,
    pub cache_read_pct: f64,
    pub output_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavingsBreakdown {
    pub local_gpu_savings_usd: f64,
    pub local_gpu_power_usd: f64,
    pub cli_and_context_savings_usd: f64,
    #[serde(default)]
    pub shadow_and_shared_savings_usd: f64,
    pub cache_savings_usd: f64,
    pub direct_equinox_saved_usd: f64,
    pub total_value_protected_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavingsOpportunity {
    pub id: String,
    pub title_pt: String,
    pub title_en: String,
    pub detail_pt: String,
    pub detail_en: String,
    pub est_monthly_usd: f64,
    /// "gateway" | "plan" | "terse" | "local"
    pub action_kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EconomicsReport {
    pub window_days: u32,
    pub updated_at: String,
    pub currency: String,
    pub usd_to_brl: f64,
    pub api_equivalent_usd: f64,
    pub projected_30d_api_usd: f64,
    pub monthly_subscriptions_usd: f64,
    pub window_subscriptions_usd: f64,
    pub roi_multiplier: f64,
    pub net_value_usd: f64,
    pub total_tasks: u64,
    pub cost_per_task_usd: f64,
    pub savings: SavingsBreakdown,
    pub potential_monthly_savings_usd: f64,
    pub cost_mix: CostMix,
    pub providers: Vec<ProviderEconomics>,
    pub projects: Vec<ProjectEconomics>,
    #[serde(default)]
    pub tail_projects: Vec<ProjectEconomics>,
    pub models: Vec<ModelEconomics>,
    pub daily: Vec<DailyCostPoint>,
    pub opportunities: Vec<SavingsOpportunity>,
}

fn normalize_economics_project(raw: &str, repo_path: Option<&str>) -> String {
    let trimmed_raw = raw.trim();
    if trimmed_raw.eq_ignore_ascii_case("web") {
        return "Equinox".to_string();
    }
    let cleaned = crate::config::human_project_name(trimmed_raw, repo_path);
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
}

/// Prefer human display casing (e.g. "Equinox" over all-lowercase "equinox") when merging
/// case-insensitive project keys across sessions and work orders!
fn prefer_display_project_name(current: &mut String, candidate: &str) {
    let cur_has_upper = current.chars().any(|c| c.is_uppercase());
    let cand_has_upper = candidate.chars().any(|c| c.is_uppercase());
    if !cur_has_upper && cand_has_upper {
        *current = candidate.to_string();
    }
}

/// Published 2026 API per-million-token pricing: `(input_usd, cache_read_usd, output_usd)`.
pub fn model_pricing_per_m(provider: &str, model: Option<&str>) -> (f64, f64, f64) {
    let m = model.unwrap_or("").to_ascii_lowercase();
    match provider {
        "claude" => {
            if m.contains("opus-3")
                || m.contains("opus-4-0")
                || m.contains("opus-4.0")
                || m.contains("opus-4-1")
                || m.contains("opus-4.1")
            {
                // Legacy Opus 3 / 4.0 / 4.1 pricing
                (15.00, 1.50, 75.00)
            } else if m.contains("opus") {
                // Modern Claude Opus 4.5 / 4.6 / 5.x pricing ($5 / $0.50 / $25)
                (5.00, 0.50, 25.00)
            } else if m.contains("haiku") {
                (0.80, 0.08, 4.00)
            } else {
                // Claude Sonnet 4.x / 5.x default
                (3.00, 0.30, 15.00)
            }
        }
        "codex" => {
            if m.contains("pro") || m.contains("o3") {
                (10.00, 2.50, 40.00)
            } else if m.contains("mini") || m.contains("nano") {
                (0.40, 0.10, 1.60)
            } else {
                // GPT-5 / Codex standard
                (2.50, 0.25, 10.00)
            }
        }
        _ => {
            // Antigravity / Gemini family
            if m.contains("flash_lite") || m.contains("flash-lite") {
                (0.10, 0.01, 0.40)
            } else if m.contains("flash") {
                (0.30, 0.03, 2.50)
            } else {
                // Gemini Pro / Neon / Hydrogen
                (2.50, 0.25, 10.00)
            }
        }
    }
}

pub(crate) fn facet_cost_breakdown(f: &SessionFacet) -> (f64, f64, f64, f64) {
    let (in_rate, cr_rate, out_rate) = model_pricing_per_m(&f.provider, f.model.as_deref());
    let output_tok = f.output_tokens.min(f.billable_tokens);
    let input_tok = f.billable_tokens.saturating_sub(output_tok);
    let input_usd = (input_tok as f64 / 1_000_000.0) * in_rate;
    let cache_read_usd = (f.cache_read_tokens as f64 / 1_000_000.0) * cr_rate;
    let output_usd = (output_tok as f64 / 1_000_000.0) * out_rate;
    // Savings from prompt cache hit (paying cache_read rate instead of raw input rate)
    let cache_savings_usd =
        (f.cache_read_tokens as f64 / 1_000_000.0) * (in_rate - cr_rate).max(0.0);
    (input_usd, cache_read_usd, output_usd, cache_savings_usd)
}

const SHADOW_COPILOT_USD_PER_MTOK: f64 = 2.0;
const SHARED_BRAIN_USD_PER_MTOK: f64 = 3.0;

pub(crate) fn compute_shadow_and_shared_savings_usd(shadow_tok: i64, shared_tok: i64) -> f64 {
    round2(
        (shadow_tok.max(0) as f64 / 1_000_000.0) * SHADOW_COPILOT_USD_PER_MTOK
            + (shared_tok.max(0) as f64 / 1_000_000.0) * SHARED_BRAIN_USD_PER_MTOK,
    )
}

pub fn compute_economics_report(db: &Db, cfg: &EquinoxConfig, window_days: u32) -> EconomicsReport {
    let days = window_days.clamp(1, 90);
    let now = Utc::now();
    let cutoff = now - Duration::days(days as i64);
    let cutoff_iso = cutoff.to_rfc3339();
    let five_hours_ago = now - Duration::hours(5);

    let facets = insights::collect_session_facets(db, cutoff, five_hours_ago);
    let wos = db.list_work_orders_since(&cutoff_iso, 50_000).unwrap_or_default();
    let (_, filter_tok_saved) = db.filter_savings_stats(days).unwrap_or((0, 0));
    let (_, ctx_blob_tok_saved) = db.context_blob_stats_since(&cutoff_iso).unwrap_or((0, 0));
    let (_, ctx_compress_tok_saved) = db.context_compress_savings_since(&cutoff_iso).unwrap_or((0, 0));
    let ctx_tok_saved = ctx_blob_tok_saved + ctx_compress_tok_saved;
    let (shadow_tok_saved, shared_tok_saved, shadow_shared_daily) = db
        .shadow_and_shared_savings_since(&cutoff_iso)
        .unwrap_or((0, 0, Vec::new()));
    let gw = mcp_gateway::get_gateway_overview(db).ok();

    let mut total_input_usd = 0.0;
    let mut total_cache_read_usd = 0.0;
    let mut total_output_usd = 0.0;
    let mut total_cache_savings_usd = 0.0;
    let mut total_tasks = 0u64;

    // Daily buckets initialized across EVERY UTC calendar day in `[cutoff.date_naive(), now.date_naive()]`
    // so rolling windows (e.g. `days=2` or `days=90`) reconcile 100% with SQLite totals!
    let mut daily_map: BTreeMap<String, DailyCostPoint> = BTreeMap::new();
    let mut cur_day = cutoff.date_naive();
    let end_day = now.date_naive();
    while cur_day <= end_day {
        let d = cur_day.format("%Y-%m-%d").to_string();
        let lbl = d.get(5..10).unwrap_or(&d).to_string();
        daily_map.insert(
            d.clone(),
            DailyCostPoint {
                day: d,
                label: lbl,
                claude_usd: 0.0,
                codex_usd: 0.0,
                gemini_usd: 0.0,
                total_usd: 0.0,
                saved_usd: 0.0,
            },
        );
        cur_day += Duration::days(1);
    }

    // Project & Model accumulators (keyed case-insensitively so "Equinox" and "equinox" never split!)
    struct ProjAcc {
        display_name: String,
        api_usd: f64,
        tasks: u64,
        sessions: u64,
        by_provider: HashMap<String, f64>,
        local_saved_usd: f64,
    }
    let mut proj_map: HashMap<String, ProjAcc> = HashMap::new();

    struct ModelAcc {
        provider: String,
        sessions: u64,
        tasks: u64,
        billable: u64,
        cache_read: u64,
        api_usd: f64,
    }
    let mut model_map: HashMap<String, ModelAcc> = HashMap::new();

    for f in &facets {
        let (in_u, cr_u, out_u, cs_u) = facet_cost_breakdown(f);
        let row_usd = in_u + cr_u + out_u;
        total_input_usd += in_u;
        total_cache_read_usd += cr_u;
        total_output_usd += out_u;
        total_cache_savings_usd += cs_u;
        total_tasks += f.real_tasks;

        if let Some(dp) = daily_map.get_mut(&f.last_active_day) {
            match f.provider.as_str() {
                "claude" => dp.claude_usd += row_usd,
                "codex" => dp.codex_usd += row_usd,
                _ => dp.gemini_usd += row_usd,
            }
            dp.total_usd += row_usd;
        }

        let proj_name = normalize_economics_project(&f.project, None);
        let proj_key = proj_name.to_lowercase();
        let pe = proj_map.entry(proj_key).or_insert_with(|| ProjAcc {
            display_name: proj_name.clone(),
            api_usd: 0.0,
            tasks: 0,
            sessions: 0,
            by_provider: HashMap::new(),
            local_saved_usd: 0.0,
        });
        prefer_display_project_name(&mut pe.display_name, &proj_name);
        pe.api_usd += row_usd;
        pe.tasks += f.real_tasks;
        pe.sessions += 1;
        *pe.by_provider.entry(f.provider.clone()).or_default() += row_usd;

        let mdl_name = f
            .model
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("{} (padrão)", f.provider));
        let me = model_map.entry(mdl_name).or_insert(ModelAcc {
            provider: f.provider.clone(),
            sessions: 0,
            tasks: 0,
            billable: 0,
            cache_read: 0,
            api_usd: 0.0,
        });
        me.sessions += 1;
        me.tasks += f.real_tasks;
        me.billable += f.billable_tokens;
        me.cache_read += f.cache_read_tokens;
        me.api_usd += row_usd;
    }

    // Local GPU offload savings (ONLY verified succeeded/applied jobs!) & honest electricity cost (ALL local runs!)
    let mut local_gpu_savings_usd = 0.0;
    let mut local_gpu_duration_ms = 0i64;
    for w in &wos {
        if w.assigned_engine == "local" {
            local_gpu_duration_ms += w.duration_ms.max(0);
        }
        let realized_tok =
            crate::db::realized_work_order_tokens_saved(&w.status, w.verify_passed, w.frontier_tokens_saved);
        if realized_tok > 0 {
            let blended_rate = blended_provider_usd_per_mtok(&w.requested_by);
            let saved_u = (realized_tok as f64 / 1_000_000.0) * blended_rate;
            local_gpu_savings_usd += saved_u;
            let day = chrono::DateTime::parse_from_rfc3339(&w.created_at)
                .map(|dt| dt.with_timezone(&Utc).format("%Y-%m-%d").to_string())
                .unwrap_or_else(|_| w.created_at.chars().take(10).collect());
            if let Some(dp) = daily_map.get_mut(&day) {
                dp.saved_usd += saved_u;
            }
            let proj = normalize_economics_project("", Some(&w.repo_path));
            let proj_key = proj.to_lowercase();
            let pe = proj_map.entry(proj_key).or_insert_with(|| ProjAcc {
                display_name: proj.clone(),
                api_usd: 0.0,
                tasks: 0,
                sessions: 0,
                by_provider: HashMap::new(),
                local_saved_usd: 0.0,
            });
            prefer_display_project_name(&mut pe.display_name, &proj);
            pe.local_saved_usd += saved_u;
        }
    }
    // ~220W average GPU load during active local inference
    let gpu_hours = (local_gpu_duration_ms as f64) / 3_600_000.0;
    let local_gpu_power_usd = round2(gpu_hours * 0.22 * cfg.economics.electricity_kwh_usd);

    let cli_and_context_savings_usd =
        round2(((filter_tok_saved + ctx_tok_saved).max(0) as f64 / 1_000_000.0) * 5.0);
    // Conservative attribution for passive background Shadow Copilot ($2/Mtok) and active Shared Brain / Handoffs / Automations ($3/Mtok)
    let shadow_and_shared_savings_usd =
        compute_shadow_and_shared_savings_usd(shadow_tok_saved, shared_tok_saved);
    for (day, sh_tok, sb_tok) in &shadow_shared_daily {
        let day_usd = (*sh_tok as f64 / 1_000_000.0) * SHADOW_COPILOT_USD_PER_MTOK
            + (*sb_tok as f64 / 1_000_000.0) * SHARED_BRAIN_USD_PER_MTOK;
        if day_usd > 0.0
            && let Some(dp) = daily_map.get_mut(day)
        {
            dp.saved_usd += day_usd;
        }
    }
    // Honestly deduct estimated local GPU electricity cost without hiding net drag below zero
    let direct_equinox_saved_usd = round2(
        local_gpu_savings_usd + shadow_and_shared_savings_usd + cli_and_context_savings_usd
            - local_gpu_power_usd,
    );

    // Per-Provider ROI & Plan Advisor
    let scale_to_30d = 30.0 / (days as f64);
    let mut providers = Vec::new();
    let mut opportunities = Vec::new();

    for (pid, label, monthly_plan) in [
        ("claude", "Claude", cfg.economics.claude_monthly_usd),
        ("codex", "Codex", cfg.economics.codex_monthly_usd),
        ("gemini", "Antigravity / Gemini", cfg.economics.gemini_monthly_usd),
    ] {
        let pf: Vec<&SessionFacet> = facets.iter().filter(|f| f.provider == pid).collect();
        let mut p_in = 0.0;
        let mut p_cr = 0.0;
        let mut p_out = 0.0;
        let mut p_cs = 0.0;
        let mut p_tasks = 0u64;
        let mut p_tokens = 0u64;
        let mut mcounts: HashMap<String, u64> = HashMap::new();
        for f in &pf {
            let (i, c, o, cs) = facet_cost_breakdown(f);
            p_in += i;
            p_cr += c;
            p_out += o;
            p_cs += cs;
            p_tasks += f.real_tasks;
            p_tokens = p_tokens.saturating_add(f.billable_tokens);
            if let Some(ref m) = f.model {
                *mcounts.entry(m.clone()).or_default() += 1;
            }
        }
        let api_eq = p_in + p_cr + p_out;
        let projected_30d = api_eq * scale_to_30d;
        let window_plan = monthly_plan * (days as f64 / 30.0);
        let roi = if window_plan > 0.01 {
            round1(api_eq / window_plan)
        } else {
            0.0
        };
        let top_model = mcounts
            .into_iter()
            .max_by_key(|(_, c)| *c)
            .map(|(m, _)| m);

        let (verdict, advice_pt, advice_en) = if monthly_plan <= 0.01 {
            (
                "free",
                "Sem custo fixo configurado.".to_string(),
                "No fixed subscription configured.".to_string(),
            )
        } else if roi >= 2.0 {
            (
                "great_value",
                format!("Excelente retorno ({roi:.1}×) — valor em API muito acima do plano."),
                format!("Great value ({roi:.1}×) — API-equivalent output far exceeds plan cost."),
            )
        } else if roi >= 0.85 {
            (
                "balanced",
                format!("Equilibrado ({roi:.1}×) — plano adequado ao seu volume atual."),
                format!("Balanced ({roi:.1}×) — plan matches your current workload."),
            )
        } else {
            let suggested = if monthly_plan >= 150.0 && projected_30d < 60.0 {
                20.0
            } else {
                0.0
            };
            let potential_save = (monthly_plan - suggested).max(0.0);
            if potential_save >= 20.0 {
                opportunities.push(SavingsOpportunity {
                    id: format!("plan_{pid}"),
                    title_pt: format!("Reavaliar plano de {label}"),
                    title_en: format!("Re-evaluate {label} plan"),
                    detail_pt: format!(
                        "Uso projetado de ~US$ {:.0}/mês em API num plano de US$ {:.0}/mês — um tier menor já cobriria seu ritmo.",
                        projected_30d, monthly_plan
                    ),
                    detail_en: format!(
                        "Projected ~${:.0}/mo API-equivalent usage on a ${:.0}/mo plan — a lower tier would cover your pace.",
                        projected_30d, monthly_plan
                    ),
                    est_monthly_usd: round2(potential_save),
                    action_kind: "plan".to_string(),
                });
            }
            (
                "underused",
                format!(
                    "Subutilizado ({roi:.1}× · proj. US$ {:.0}/mês em API vs plano de US$ {:.0}).",
                    projected_30d, monthly_plan
                ),
                format!(
                    "Underused ({roi:.1}× · ~${:.0}/mo projected API value vs ${:.0} plan).",
                    projected_30d, monthly_plan
                ),
            )
        };

        providers.push(ProviderEconomics {
            provider: pid.to_string(),
            label: label.to_string(),
            monthly_plan_usd: round2(monthly_plan),
            window_plan_usd: round2(window_plan),
            api_equivalent_usd: round2(api_eq),
            projected_30d_api_usd: round2(projected_30d),
            roi_multiplier: roi,
            input_usd: round2(p_in),
            cache_read_usd: round2(p_cr),
            output_usd: round2(p_out),
            cache_savings_usd: round2(p_cs),
            tasks_count: p_tasks,
            sessions_count: pf.len() as u64,
            billable_tokens: p_tokens,
            cost_per_1m_usd: if p_tokens > 0 && window_plan > 0.01 {
                round2(window_plan / (p_tokens as f64 / 1_000_000.0))
            } else {
                0.0
            },
            cost_per_task_usd: if p_tasks > 0 {
                round2(api_eq / p_tasks as f64)
            } else {
                0.0
            },
            top_model,
            verdict: verdict.to_string(),
            advice_pt,
            advice_en,
        });
    }

    // Add Gateway & Terse Mode financial opportunities
    if let Some(ref g) = gw {
        if g.potential_additional_savings >= 4000 {
            // Estimate ~250 turns/month paying Turn-0 MCP schema overhead across sessions
            let monthly_turn0_tokens = (g.potential_additional_savings as f64) * 250.0;
            let est_usd = round2((monthly_turn0_tokens / 1_000_000.0) * 3.0);
            if est_usd >= 3.0 {
                opportunities.push(SavingsOpportunity {
                    id: "gateway_turn0".to_string(),
                    title_pt: format!("Modo leve nas {} ferramentas do Turno 0", g.total_servers),
                    title_en: format!("Enable lean mode on {} Turn-0 MCP servers", g.total_servers),
                    detail_pt: format!(
                        "Remove ~{}k tokens fixos do início de cada sessão carregando ferramentas só sob demanda.",
                        g.potential_additional_savings / 1000
                    ),
                    detail_en: format!(
                        "Removes ~{}k fixed tokens from every session start by loading tools strictly on demand.",
                        g.potential_additional_savings / 1000
                    ),
                    est_monthly_usd: est_usd,
                    action_kind: "gateway".to_string(),
                });
            }
        }
    }

    if cfg.routing.terse_mode == "off" && total_output_usd > 10.0 {
        let est_save = round2(total_output_usd * scale_to_30d * 0.40);
        if est_save >= 5.0 {
            opportunities.push(SavingsOpportunity {
                id: "terse_mode".to_string(),
                title_pt: "Ativar Modo Direto nas respostas".to_string(),
                title_en: "Enable Direct Mode for concise replies".to_string(),
                detail_pt: "Tokens de saída custam 4×–5× mais que entrada; respostas diretas economizam ~40% dessa fatia.".to_string(),
                detail_en: "Output tokens cost 4×–5× more than input; concise replies trim ~40% of output spend.".to_string(),
                est_monthly_usd: est_save,
                action_kind: "terse".to_string(),
            });
        }
    }

    opportunities.sort_by(|a, b| b.est_monthly_usd.total_cmp(&a.est_monthly_usd));
    // Avoid double-counting overlapping plan-downgrade cash savings + API-equivalent usage savings
    let plan_savings_sum: f64 = opportunities
        .iter()
        .filter(|o| o.action_kind == "plan")
        .map(|o| o.est_monthly_usd)
        .sum();
    let usage_savings_sum: f64 = opportunities
        .iter()
        .filter(|o| o.action_kind != "plan")
        .map(|o| o.est_monthly_usd)
        .sum();
    let potential_monthly_savings_usd = round2(plan_savings_sum.max(usage_savings_sum));

    let api_equivalent_usd = total_input_usd + total_cache_read_usd + total_output_usd;
    let projected_30d_api_usd = api_equivalent_usd * scale_to_30d;
    let monthly_subscriptions_usd = cfg.economics.claude_monthly_usd
        + cfg.economics.codex_monthly_usd
        + cfg.economics.gemini_monthly_usd;
    let window_subscriptions_usd = monthly_subscriptions_usd * (days as f64 / 30.0);
    let roi_multiplier = if window_subscriptions_usd > 0.01 {
        round1(api_equivalent_usd / window_subscriptions_usd)
    } else {
        0.0
    };
    let net_value_usd = round2(api_equivalent_usd - window_subscriptions_usd);

    let safe_total = api_equivalent_usd.max(0.0001);
    let cost_mix = CostMix {
        input_usd: round2(total_input_usd),
        cache_read_usd: round2(total_cache_read_usd),
        output_usd: round2(total_output_usd),
        input_pct: round1((total_input_usd / safe_total) * 100.0),
        cache_read_pct: round1((total_cache_read_usd / safe_total) * 100.0),
        output_pct: round1((total_output_usd / safe_total) * 100.0),
    };

    // Sort unrounded project accumulators BEFORE rounding, then allocate exact integer cents (Hamilton largest-remainder)
    // so displayed rows ALWAYS sum to the EXACT global total cent — even when all rows are tiny fractions like 12×$0.006!
    let mut raw_projects: Vec<(String, ProjAcc)> = proj_map.into_iter().collect();
    raw_projects.sort_by(|a, b| {
        (b.1.api_usd + b.1.local_saved_usd)
            .total_cmp(&(a.1.api_usd + a.1.local_saved_usd))
            .then_with(|| a.0.cmp(&b.0))
    });

    let target_api_cents = (api_equivalent_usd * 100.0).round() as i64;
    let target_saved_cents = (local_gpu_savings_usd * 100.0).round() as i64;

    let tail = if raw_projects.len() > 12 {
        raw_projects.split_off(12)
    } else {
        Vec::new()
    };

    struct PendingRow {
        project: String,
        raw_api: f64,
        raw_saved: f64,
        tasks: u64,
        sessions: u64,
        top_provider: String,
        is_other_bucket: bool,
        other_count: usize,
    }

    let mut pending: Vec<PendingRow> = raw_projects
        .into_iter()
        .map(|(_key, acc)| {
            let top_provider = acc
                .by_provider
                .into_iter()
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(p, _)| p)
                .unwrap_or_else(|| "local".into());
            PendingRow {
                project: acc.display_name,
                raw_api: acc.api_usd,
                raw_saved: acc.local_saved_usd,
                tasks: acc.tasks,
                sessions: acc.sessions,
                top_provider,
                is_other_bucket: false,
                other_count: 0,
            }
        })
        .collect();

    let mut pending_tail: Vec<PendingRow> = Vec::new();
    if !tail.is_empty() {
        let rest_count = tail.len();
        let mut rest_api = 0.0;
        let mut rest_saved = 0.0;
        let mut rest_tasks = 0u64;
        let mut rest_sess = 0u64;
        let mut rest_by_prov: HashMap<String, f64> = HashMap::new();
        for (_, acc) in tail {
            let item_top_provider = acc
                .by_provider
                .iter()
                .max_by(|a, b| a.1.total_cmp(b.1))
                .map(|(p, _)| p.clone())
                .unwrap_or_else(|| "local".into());
            pending_tail.push(PendingRow {
                project: acc.display_name.clone(),
                raw_api: acc.api_usd,
                raw_saved: acc.local_saved_usd,
                tasks: acc.tasks,
                sessions: acc.sessions,
                top_provider: item_top_provider,
                is_other_bucket: false,
                other_count: 0,
            });
            rest_api += acc.api_usd;
            rest_saved += acc.local_saved_usd;
            rest_tasks += acc.tasks;
            rest_sess += acc.sessions;
            for (p, v) in acc.by_provider {
                *rest_by_prov.entry(p).or_default() += v;
            }
        }
        let rest_top_provider = rest_by_prov
            .into_iter()
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(p, _)| p)
            .unwrap_or_else(|| "local".into());
        pending.push(PendingRow {
            project: format!("Outros projetos ({rest_count})"),
            raw_api: rest_api,
            raw_saved: rest_saved,
            tasks: rest_tasks,
            sessions: rest_sess,
            top_provider: rest_top_provider,
            is_other_bucket: true,
            other_count: rest_count,
        });
    }

    let raw_api_vec: Vec<f64> = pending.iter().map(|r| r.raw_api).collect();
    let raw_saved_vec: Vec<f64> = pending.iter().map(|r| r.raw_saved).collect();
    let alloc_api_cents = allocate_exact_cents(&raw_api_vec, target_api_cents);
    let alloc_saved_cents = allocate_exact_cents(&raw_saved_vec, target_saved_cents);

    // R2-P2-06: Allocate exact integer cents inside `tail_projects` against the exact cent budget
    // allocated to the "Outros projetos" aggregate bucket so `sum(tail_projects) === other_bucket`!
    let tail_projects: Vec<ProjectEconomics> = if !pending_tail.is_empty() {
        let other_idx = pending.len() - 1;
        let other_api_cents = alloc_api_cents[other_idx];
        let other_saved_cents = alloc_saved_cents[other_idx];
        let tail_raw_api: Vec<f64> = pending_tail.iter().map(|r| r.raw_api).collect();
        let tail_raw_saved: Vec<f64> = pending_tail.iter().map(|r| r.raw_saved).collect();
        let tail_alloc_api = allocate_exact_cents(&tail_raw_api, other_api_cents);
        let tail_alloc_saved = allocate_exact_cents(&tail_raw_saved, other_saved_cents);
        pending_tail
            .into_iter()
            .enumerate()
            .map(|(idx, row)| ProjectEconomics {
                project: row.project,
                api_equivalent_usd: (tail_alloc_api[idx] as f64) / 100.0,
                share_pct: round1((row.raw_api / safe_total) * 100.0),
                tasks_count: row.tasks,
                sessions_count: row.sessions,
                cost_per_task_usd: if row.tasks > 0 {
                    round2(row.raw_api / row.tasks as f64)
                } else {
                    0.0
                },
                top_provider: row.top_provider,
                local_savings_usd: (tail_alloc_saved[idx] as f64) / 100.0,
                is_other_bucket: false,
                other_count: 0,
            })
            .collect()
    } else {
        Vec::new()
    };

    let projects: Vec<ProjectEconomics> = pending
        .into_iter()
        .enumerate()
        .map(|(idx, row)| {
            let api_usd = (alloc_api_cents[idx] as f64) / 100.0;
            let saved_usd = (alloc_saved_cents[idx] as f64) / 100.0;
            ProjectEconomics {
                project: row.project,
                api_equivalent_usd: api_usd,
                share_pct: round1((row.raw_api / safe_total) * 100.0),
                tasks_count: row.tasks,
                sessions_count: row.sessions,
                cost_per_task_usd: if row.tasks > 0 {
                    round2(row.raw_api / row.tasks as f64)
                } else {
                    0.0
                },
                top_provider: row.top_provider,
                local_savings_usd: saved_usd,
                is_other_bucket: row.is_other_bucket,
                other_count: row.other_count,
            }
        })
        .collect();

    let mut models: Vec<ModelEconomics> = model_map
        .into_iter()
        .map(|(model, acc)| ModelEconomics {
            model,
            provider: acc.provider,
            sessions: acc.sessions,
            tasks: acc.tasks,
            billable_tokens: acc.billable,
            cache_read_tokens: acc.cache_read,
            api_equivalent_usd: round2(acc.api_usd),
            cost_per_task_usd: if acc.tasks > 0 {
                round2(acc.api_usd / acc.tasks as f64)
            } else {
                0.0
            },
        })
        .collect();
    models.sort_by(|a, b| b.api_equivalent_usd.total_cmp(&a.api_equivalent_usd));
    models.truncate(10);

    let mut daily: Vec<DailyCostPoint> = daily_map.into_values().collect();
    // Hamilton exact-cent allocation on BOTH daily saved_usd AND daily total_usd so sums reconcile to $0.00!
    let raw_daily_saved: Vec<f64> = daily.iter().map(|d| d.saved_usd).collect();
    let target_saved_cents =
        (round2(local_gpu_savings_usd + shadow_and_shared_savings_usd) * 100.0).round() as i64;
    let alloc_daily_saved = allocate_exact_cents(&raw_daily_saved, target_saved_cents);

    let raw_daily_total: Vec<f64> = daily.iter().map(|d| d.total_usd).collect();
    let target_api_cents = (round2(api_equivalent_usd) * 100.0).round() as i64;
    let alloc_daily_total = allocate_exact_cents(&raw_daily_total, target_api_cents);

    let mut sum_claude_cents: i64 = 0;
    let mut sum_codex_cents: i64 = 0;
    let mut sum_gemini_cents: i64 = 0;
    for (i, d) in daily.iter_mut().enumerate() {
        // M2: Allocate each day's exact total cents across its 3 provider components via Hamilton largest-remainder
        // so `claude_usd + codex_usd + gemini_usd == total_usd` to $0.00 on EVERY SINGLE DAY!
        let day_total_cents = alloc_daily_total[i];
        let prov_cents = allocate_exact_cents(&[d.claude_usd, d.codex_usd, d.gemini_usd], day_total_cents);
        sum_claude_cents += prov_cents[0];
        sum_codex_cents += prov_cents[1];
        sum_gemini_cents += prov_cents[2];
        d.claude_usd = round2(prov_cents[0] as f64 / 100.0);
        d.codex_usd = round2(prov_cents[1] as f64 / 100.0);
        d.gemini_usd = round2(prov_cents[2] as f64 / 100.0);
        d.total_usd = round2(day_total_cents as f64 / 100.0);
        d.saved_usd = round2(alloc_daily_saved[i] as f64 / 100.0);
    }

    // M11-02: Establish canonical integer-cent totals FIRST, allocate provider cards (API equiv, billing components,
    // window subscriptions, AND 30d projection) deterministically via Hamilton largest-remainder, then derive ALL
    // consolidated report totals (`api_equivalent_usd`, `projected_30d_api_usd`, `window_subscriptions_usd`,
    // `cost_mix`, `roi_multiplier`, `net_value_usd`) strictly from those reconciled provider cents ($0.00 drift!).
    let target_win_sub_cents = (round2(window_subscriptions_usd) * 100.0).round() as i64;
    let raw_win_subs: Vec<f64> = providers.iter().map(|p| p.monthly_plan_usd * (days as f64 / 30.0)).collect();
    let alloc_win_sub_cents = allocate_exact_cents(&raw_win_subs, target_win_sub_cents);
    for (p, &sub_c) in providers.iter_mut().zip(alloc_win_sub_cents.iter()) {
        p.window_plan_usd = round2(sub_c as f64 / 100.0);
    }

    if !daily.is_empty() {
        for p in providers.iter_mut() {
            let exact_cents = match p.provider.as_str() {
                "claude" => Some(sum_claude_cents),
                "codex" => Some(sum_codex_cents),
                "gemini" => Some(sum_gemini_cents),
                _ => None,
            };
            if let Some(c) = exact_cents {
                let comp_cents = allocate_exact_cents(&[p.input_usd, p.cache_read_usd, p.output_usd], c);
                p.input_usd = round2(comp_cents[0] as f64 / 100.0);
                p.cache_read_usd = round2(comp_cents[1] as f64 / 100.0);
                p.output_usd = round2(comp_cents[2] as f64 / 100.0);
                p.api_equivalent_usd = round2(c as f64 / 100.0);
                p.roi_multiplier = if p.window_plan_usd > 0.01 {
                    round1(p.api_equivalent_usd / p.window_plan_usd)
                } else {
                    0.0
                };
                if p.tasks_count > 0 {
                    p.cost_per_task_usd = round2(p.api_equivalent_usd / p.tasks_count as f64);
                }
            }
        }
    }

    // Reconcile 30d projections across provider cards so `sum(card.projected_30d_api_usd) == report.projected_30d_api_usd` to $0.00!
    let reconciled_api_cents: i64 = providers
        .iter()
        .map(|p| (round2(p.api_equivalent_usd) * 100.0).round() as i64)
        .sum();
    let final_api_equivalent_usd = if !daily.is_empty() {
        round2(reconciled_api_cents as f64 / 100.0)
    } else {
        round2(api_equivalent_usd)
    };
    let final_projected_30d_cents = (round2(final_api_equivalent_usd * scale_to_30d) * 100.0).round() as i64;
    let raw_proj: Vec<f64> = providers.iter().map(|p| p.api_equivalent_usd * scale_to_30d).collect();
    let alloc_proj_cents = allocate_exact_cents(&raw_proj, final_projected_30d_cents);
    for (p, &proj_c) in providers.iter_mut().zip(alloc_proj_cents.iter()) {
        p.projected_30d_api_usd = round2(proj_c as f64 / 100.0);
    }
    let final_projected_30d_usd = round2(final_projected_30d_cents as f64 / 100.0);
    let final_window_subscriptions_usd = round2(target_win_sub_cents as f64 / 100.0);
    let final_roi_multiplier = if final_window_subscriptions_usd > 0.01 {
        round1(final_api_equivalent_usd / final_window_subscriptions_usd)
    } else {
        0.0
    };
    let final_net_value_usd = round2(final_api_equivalent_usd - final_window_subscriptions_usd);

    // Derive consolidated `cost_mix` strictly from reconciled provider component cents ($0.00 diff across all windows!)
    let mix_in_cents: i64 = providers.iter().map(|p| (round2(p.input_usd) * 100.0).round() as i64).sum();
    let mix_cr_cents: i64 = providers.iter().map(|p| (round2(p.cache_read_usd) * 100.0).round() as i64).sum();
    let mix_out_cents: i64 = providers.iter().map(|p| (round2(p.output_usd) * 100.0).round() as i64).sum();
    let mix_in_usd = round2(mix_in_cents as f64 / 100.0);
    let mix_cr_usd = round2(mix_cr_cents as f64 / 100.0);
    let mix_out_usd = round2(mix_out_cents as f64 / 100.0);
    let mix_safe_total = final_api_equivalent_usd.max(0.0001);
    let reconciled_cost_mix = CostMix {
        input_usd: mix_in_usd,
        cache_read_usd: mix_cr_usd,
        output_usd: mix_out_usd,
        input_pct: round1((mix_in_usd / mix_safe_total) * 100.0),
        cache_read_pct: round1((mix_cr_usd / mix_safe_total) * 100.0),
        output_pct: round1((mix_out_usd / mix_safe_total) * 100.0),
    };
    let _ = (projected_30d_api_usd, roi_multiplier, net_value_usd, cost_mix);

    EconomicsReport {
        window_days: days,
        updated_at: now.to_rfc3339(),
        currency: cfg.economics.currency.clone(),
        usd_to_brl: cfg.economics.usd_to_brl,
        api_equivalent_usd: final_api_equivalent_usd,
        projected_30d_api_usd: final_projected_30d_usd,
        monthly_subscriptions_usd: round2(monthly_subscriptions_usd),
        window_subscriptions_usd: final_window_subscriptions_usd,
        roi_multiplier: final_roi_multiplier,
        net_value_usd: final_net_value_usd,
        total_tasks,
        cost_per_task_usd: if total_tasks > 0 {
            round2(final_api_equivalent_usd / total_tasks as f64)
        } else {
            0.0
        },
        savings: SavingsBreakdown {
            local_gpu_savings_usd: round2(local_gpu_savings_usd),
            local_gpu_power_usd,
            cli_and_context_savings_usd,
            shadow_and_shared_savings_usd,
            cache_savings_usd: round2(total_cache_savings_usd),
            direct_equinox_saved_usd,
            total_value_protected_usd: round2(direct_equinox_saved_usd + total_cache_savings_usd),
        },
        potential_monthly_savings_usd,
        cost_mix: reconciled_cost_mix,
        providers,
        projects,
        tail_projects,
        models,
        daily,
        opportunities,
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Deterministic integer-cent largest-remainder (Hamilton) allocation:
/// guarantees `sum(output) == target_cents` with zero clamping drift even for adversarial fractional rows (e.g. 12×$0.006 + $0.001).
fn allocate_exact_cents(values_usd: &[f64], target_cents: i64) -> Vec<i64> {
    if values_usd.is_empty() {
        return Vec::new();
    }
    let target = target_cents.max(0);
    let mut floors: Vec<i64> = Vec::with_capacity(values_usd.len());
    let mut remainders: Vec<(usize, f64)> = Vec::with_capacity(values_usd.len());
    let mut floor_sum: i64 = 0;
    for (idx, &v) in values_usd.iter().enumerate() {
        let exact = (v.max(0.0)) * 100.0;
        let fl = exact.floor() as i64;
        floors.push(fl);
        floor_sum += fl;
        remainders.push((idx, exact - fl as f64));
    }
    let mut diff = target - floor_sum;
    if diff > 0 {
        remainders.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let n = floors.len();
        for step in 0..(diff as usize) {
            let idx = remainders[step % n].0;
            floors[idx] += 1;
        }
    } else if diff < 0 {
        remainders.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(&a.0)));
        for &(idx, _) in &remainders {
            while diff < 0 && floors[idx] > 0 {
                floors[idx] -= 1;
                diff += 1;
            }
            if diff == 0 {
                break;
            }
        }
    }
    floors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pricing_and_cost_breakdown_compute_realistic_usd_and_cache_savings() {
        let (in_r, cr_r, out_r) = model_pricing_per_m("claude", Some("claude-sonnet-4-6"));
        assert_eq!((in_r, cr_r, out_r), (3.0, 0.30, 15.0));
        assert_eq!(model_pricing_per_m("claude", Some("claude-opus-5-5")), (5.0, 0.50, 25.0));
        assert_eq!(model_pricing_per_m("claude", Some("claude-opus-4-1")), (15.0, 1.50, 75.0));

        let f = SessionFacet {
            provider: "claude".into(),
            session_id: "s1".into(),
            project: "Equinox".into(),
            model: Some("claude-sonnet-4-6".into()),
            category: "feature".into(),
            last_active_at: Utc::now().to_rfc3339(),
            last_active_day: Utc::now().format("%Y-%m-%d").to_string(),
            real_tasks: 2,
            billable_tokens: 1_200_000, // 1M input + 200k output
            cache_read_tokens: 2_000_000,
            output_tokens: 200_000,
            peak_context_tokens: 80_000,
            five_hour_tokens: 1_200_000,
            tool_calls: 10,
            tool_errors: 0,
            friction_loops: 0,
            hook_redirects: 0,
            quality_score: 95,
            obese: false,
        };
        let (in_u, cr_u, out_u, cs_u) = facet_cost_breakdown(&f);
        // 1M * $3 = $3, 2M * $0.30 = $0.60, 200k * $15 = $3.00 => total $6.60
        assert!((in_u - 3.0).abs() < 0.01);
        assert!((cr_u - 0.60).abs() < 0.01);
        assert!((out_u - 3.0).abs() < 0.01);
        // Cache saved 2M * ($3 - $0.30) = $5.40
        assert!((cs_u - 5.40).abs() < 0.01);
    }

    #[test]
    fn hamilton_integer_cent_allocation_reconciles_adversarial_fractional_rows() {
        // Codex M4 adversarial edge case: twelve $0.006 rows + one $0.001 remainder = $0.073 -> 7 cents!
        let mut vals = vec![0.006; 12];
        vals.push(0.001);
        let total: f64 = vals.iter().sum();
        let target_cents = (total * 100.0).round() as i64;
        assert_eq!(target_cents, 7);
        let cents = allocate_exact_cents(&vals, target_cents);
        assert_eq!(cents.iter().sum::<i64>(), 7);
        assert!(cents.iter().all(|&c| c >= 0));
    }

    #[test]
    fn l21_01_terse_mode_epoch_invalidation_blocks_stale_economics_republication() {
        let ep0 = EquinoxConfig::quota_cache_epoch();
        let mut stale_cfg = EquinoxConfig::default();
        stale_cfg.routing.terse_mode = "off".into();
        let mut new_cfg = stale_cfg.clone();
        new_cfg.routing.terse_mode = "ultra".into();
        assert_ne!(EconomicsCacheSig::from_cfg(&stale_cfg), EconomicsCacheSig::from_cfg(&new_cfg));

        // Simulate `set_terse_mode` advancing epoch atomically under lock
        EquinoxConfig::invalidate_quota_caches();
        let mut stale_published = false;
        assert!(
            !EquinoxConfig::publish_if_quota_epoch(ep0, || {
                stale_published = true;
            }),
            "In-flight economics computation from pre-terse-mode epoch MUST NOT repopulate warm cache!"
        );
        assert!(!stale_published);
    }

    #[test]
    fn cycle2_corrupted_project_names_collapse_to_general_sessions() {
        assert_eq!(normalize_economics_project("===", None), "Sessões gerais");
        assert_eq!(normalize_economics_project("---", None), "Sessões gerais");
        assert_eq!(normalize_economics_project("   ", None), "Sessões gerais");
        assert_eq!(normalize_economics_project("Geral", None), "Sessões gerais");
        assert_eq!(normalize_economics_project("web", None), "Equinox");
        assert_eq!(
            normalize_economics_project("web", Some(r"D:\Dev\outfight\Equinox\web")),
            "Equinox"
        );
        assert_eq!(
            normalize_economics_project("Hearthbar", Some(r"D:\Dev\games\Hearthbar")),
            "Hearthbar"
        );
        let mut display = "equinox".to_string();
        prefer_display_project_name(&mut display, "Equinox");
        assert_eq!(display, "Equinox");
        prefer_display_project_name(&mut display, "equinox");
        assert_eq!(display, "Equinox");
    }

    #[test]
    fn shadow_and_shared_brain_events_contribute_conservatively_without_double_counting() {
        let dir = std::env::temp_dir().join(format!("eqx_econ_shadow_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();
        // `db.log_event(kind, provider, title, detail, tokens_local, tokens_saved)`
        // Record 500k shadow_review ($1.00 @ $2/M), 1M mcp_call ($3.00 @ $3/M), plus 200k cli_filter ($1.00 @ $5/M)
        let _ = db.log_event("shadow_review", "claude", "Shadow Pre-Review", "ok", 10_000, 500_000);
        let _ = db.log_event("mcp_call", "codex", "Context digest", "ok", 0, 1_000_000);
        let _ = db.log_event("cli_filter", "local", "Filter test output", "ok", 0, 200_000);
        // `offload` and `context_compress` events must NOT be double-counted in shadow_and_shared_savings_since
        let _ = db.log_event("offload", "local", "WO offload", "ok", 50_000, 900_000);
        let _ = db.log_event("context_compress", "local", "Compress", "ok", 5_000, 400_000);

        let cutoff = (Utc::now() - Duration::days(30)).to_rfc3339();
        let (sh_tok, sb_tok, per_day) = db.shadow_and_shared_savings_since(&cutoff).unwrap();
        assert_eq!(sh_tok, 500_000);
        assert_eq!(sb_tok, 1_000_000);
        assert_eq!(per_day.len(), 1);
        assert_eq!(per_day[0].1, 500_000);
        assert_eq!(per_day[0].2, 1_000_000);

        let shadow_shared_usd = compute_shadow_and_shared_savings_usd(sh_tok, sb_tok);
        assert!((shadow_shared_usd - 4.00).abs() < 0.001);
        let (_, cli_tok) = db.filter_savings_stats(30).unwrap();
        assert_eq!(cli_tok, 200_000);
        let (_, cmp_tok) = db.context_compress_savings_since(&cutoff).unwrap();
        assert_eq!(cmp_tok, 400_000);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
