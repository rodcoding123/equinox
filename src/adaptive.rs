use crate::config::{self, EquinoxConfig, ResourceBudgetConfig, WeeklyQuotaConfig};
use crate::db::{AdaptiveProfileRow, AdaptiveTrajectoryRow, Db, WorkOrder};
use chrono::{Datelike, Duration as ChronoDuration, Local, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use uuid::Uuid;

const MAX_TELEMETRY_SAMPLES: usize = 60;
const REWORK_WINDOW_SECS: i64 = 8 * 60;
const PROBE_COOLDOWN_SECS: i64 = 90 * 60;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LevelSpec {
    pub level: u8,
    pub code: String,
    pub name_pt: String,
    pub max_files: usize,
    pub max_file_lines: usize,
    pub max_spec_chars: usize,
    pub sla_secs: u64,
    pub verify_required: bool,
    pub examples_pt: String,
}

#[derive(Debug, Clone, Copy)]
pub struct ProviderEconomics {
    pub label: &'static str,
    /// Blended value per 1M frontier tokens saved by offloading
    pub saved_usd_per_1m: f64,
    /// Blended cost per 1M frontier tokens spent writing specs, reviewing diffs, or fixing rework
    pub review_usd_per_1m: f64,
    /// Minimum first-pass accuracy required before Equinox promotes to a harder level
    pub min_win_rate: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceTelemetrySample {
    pub captured_at: String,
    pub gpu_util_pct: Option<u8>,
    pub vram_used_pct: Option<u8>,
    pub vram_free_gb: Option<f32>,
    pub ram_free_gb: f32,
    pub ram_used_pct: u8,
    pub cpu_load_pct: u8,
    pub active_ai_sessions: usize,
    pub local_queue_busy: bool,
    pub within_budget: bool,
    pub headroom_pct: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BudgetEnvelopeStatus {
    pub captured_at: String,
    pub adaptive_enabled: bool,
    pub preset: String,
    pub within_budget: bool,
    pub headroom_pct: u8,
    pub gpu_idle_opportunity_pct: u8,
    pub blocking_reason_pt: Option<String>,
    pub ram_free_gb: f32,
    pub ram_total_gb: f32,
    pub ram_used_pct: u8,
    pub vram_used_pct: Option<u8>,
    pub vram_used_gb: Option<f32>,
    pub vram_total_gb: Option<f32>,
    pub gpu_util_pct: Option<u8>,
    pub cpu_load_pct: u8,
    pub active_ai_sessions: usize,
    pub local_queue_busy: bool,
    pub load_level: String,
    pub summary_pt: String,
    #[serde(default)]
    pub model_placement: config::ModelPlacement,
    #[serde(default)]
    pub estimated_ram_spill_gb: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectiveAllowance {
    pub provider: String,
    pub local_model: String,
    pub current_level: u8,
    pub probe_level: Option<u8>,
    pub manual_override_level: Option<u8>,
    pub sweet_spot_level: Option<u8>,
    pub effective_level: u8,
    pub spec: LevelSpec,
    pub within_budget: bool,
    pub headroom_pct: u8,
    pub gpu_idle_opportunity_pct: u8,
    pub blocking_reason_pt: Option<String>,
    pub avg_net_roi_usd: f64,
    pub first_pass_rate_pct: u8,
    pub total_runs: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdaptiveProfileView {
    pub provider: String,
    pub provider_label: String,
    pub local_model: String,
    pub is_active_model: bool,
    pub current_level: u8,
    pub effective_level: u8,
    pub sweet_spot_level: Option<u8>,
    pub probe_level: Option<u8>,
    pub manual_override_level: Option<u8>,
    pub level_spec: LevelSpec,
    pub consecutive_wins: i64,
    pub consecutive_losses: i64,
    pub probe_wins: i64,
    pub total_runs: i64,
    pub first_pass_rate_pct: u8,
    pub rework_rate_pct: u8,
    pub avg_quality_score: u8,
    pub gross_saved_usd: f64,
    pub review_and_rework_usd: f64,
    pub total_net_roi_usd: f64,
    pub avg_net_roi_usd: f64,
    pub status_badge: String,
    pub last_transition_reason: String,
    pub directive_preview: String,
    pub cooldown_until: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrontierCurvePoint {
    pub provider: String,
    pub local_model: String,
    #[serde(default)]
    pub model_label: String,
    pub level: u8,
    pub level_code: String,
    pub runs: usize,
    #[serde(default)]
    pub unverified_runs: usize,
    #[serde(default)]
    pub verified_runs: usize,
    pub first_pass_pct: u8,
    pub rework_pct: u8,
    pub avg_duration_s: f64,
    pub avg_quality: u8,
    pub avg_gross_usd: f64,
    pub avg_review_usd: f64,
    pub avg_net_roi_usd: f64,
    pub total_net_roi_usd: f64,
    /// "otimo" | "lucrativo" | "equilibrio" | "saturado" | "calibrando"
    pub verdict: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelRealWorldRoi {
    pub model: String,
    pub total_runs: usize,
    pub first_pass_pct: u8,
    pub rework_pct: u8,
    pub avg_net_roi_usd: f64,
    pub total_net_roi_usd: f64,
    pub highest_profitable_level: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderWeeklyQuota {
    pub provider: String,
    pub label: String,
    pub monthly_plan_usd: f64,
    /// 0=Mon .. 6=Sun
    pub reset_weekday: u8,
    pub reset_day_label_pt: String,
    pub last_reset_at: String,
    pub next_reset_at: String,
    pub hours_until_reset: i64,
    pub reset_countdown_pt: String,
    pub week_elapsed_pct: u8,
    pub weekly_tokens_used: u64,
    pub weekly_cap_tokens: u64,
    pub weekly_used_pct: u8,
    /// Positive = burning faster than week elapsed; negative = surplus remaining
    pub pacing_delta_pct: i16,
    /// "use_or_lose" | "surplus" | "on_pace" | "hot" | "critical"
    pub status: String,
    pub status_label_pt: String,
    pub recommended_action_pt: String,
    pub recommended_peer_fallback: Option<String>,
    pub strength_hint_pt: String,
    // v5.10.0 Live Telemetry / MCP Report / Honest API-$ Fields
    #[serde(default)]
    pub tier_id: String,
    #[serde(default)]
    pub tier_name: String,
    /// "live_telemetry" | "mcp_report" | "user_calibrated" | "estimated_api"
    #[serde(default)]
    pub data_source: String,
    #[serde(default)]
    pub data_source_label_pt: String,
    #[serde(default)]
    pub weekly_api_usd_used: f64,
    #[serde(default)]
    pub weekly_api_cap_usd: f64,
    #[serde(default)]
    pub reset_exact_label_pt: String,
    #[serde(default)]
    pub reported_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WeeklyCoordinatorSummary {
    pub plan_bundle: String,
    pub total_monthly_usd: f64,
    pub providers: Vec<ProviderWeeklyQuota>,
    pub priority_provider: String,
    pub priority_label: String,
    pub conserve_providers: Vec<String>,
    pub distinct_reset_days: usize,
    pub coordinator_headline_pt: String,
    pub trio_economics_note_pt: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateWeeklyQuotaReq {
    pub plan_bundle: Option<String>,
    pub claude_tier: Option<String>,
    pub codex_tier: Option<String>,
    pub gemini_tier: Option<String>,
    pub claude_reset_weekday: Option<u8>,
    pub codex_reset_weekday: Option<u8>,
    pub gemini_reset_weekday: Option<u8>,
    pub claude_weekly_cap: Option<u64>,
    pub codex_weekly_cap: Option<u64>,
    pub gemini_weekly_cap: Option<u64>,
    pub claude_monthly_usd: Option<f64>,
    pub codex_monthly_usd: Option<f64>,
    pub gemini_monthly_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdaptiveDashboard {
    pub generated_at: String,
    pub active_local_model: String,
    pub currency: String,
    pub usd_to_brl: f64,
    pub budget: ResourceBudgetConfig,
    pub weekly_quota: WeeklyQuotaConfig,
    pub weekly_coordinator: WeeklyCoordinatorSummary,
    pub portfolio_optimizer: crate::portfolio::PlanPortfolioOptimizer,
    pub envelope: BudgetEnvelopeStatus,
    pub levels: Vec<LevelSpec>,
    pub profiles: Vec<AdaptiveProfileView>,
    pub curve: Vec<FrontierCurvePoint>,
    pub trajectory: Vec<AdaptiveTrajectoryRow>,
    pub telemetry_history: Vec<ResourceTelemetrySample>,
    pub insights_pt: Vec<String>,
    pub summary_totals: AdaptiveSummaryTotals,
    /// M12-03: Exact time-windowed adaptive totals matching `/api/economics?days=7` and `?days=30`!
    pub summary_totals_7d: AdaptiveSummaryTotals,
    pub summary_totals_30d: AdaptiveSummaryTotals,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdaptiveSummaryTotals {
    pub total_trajectories: usize,
    pub total_gross_usd: f64,
    pub total_review_rework_usd: f64,
    pub total_energy_usd: f64,
    pub total_net_roi_usd: f64,
    pub overall_first_pass_pct: u8,
    pub overall_rework_pct: u8,
    pub rework_events_caught: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateBudgetReq {
    pub preset: Option<String>,
    pub adaptive_enabled: Option<bool>,
    pub min_free_ram_gb: Option<f32>,
    pub max_vram_pct: Option<u8>,
    pub max_cpu_pct: Option<u8>,
    pub max_gpu_util_pct: Option<u8>,
    pub max_level_cap: Option<u8>,
    pub allow_probe_when_idle: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateProfileReq {
    pub provider: String,
    pub local_model: Option<String>,
    /// "set_level" | "probe_next" | "reset_auto"
    pub action: String,
    pub level: Option<u8>,
}

fn telemetry_ring() -> &'static Mutex<VecDeque<ResourceTelemetrySample>> {
    static RING: OnceLock<Mutex<VecDeque<ResourceTelemetrySample>>> = OnceLock::new();
    RING.get_or_init(|| Mutex::new(VecDeque::with_capacity(MAX_TELEMETRY_SAMPLES + 2)))
}

pub fn normalize_provider(raw: &str) -> &'static str {
    let low = raw.trim().to_ascii_lowercase();
    if low.contains("claude") || low.contains("anthropic") {
        "claude"
    } else if low.contains("codex") || low.contains("openai") || low.contains("gpt") {
        "codex"
    } else {
        "gemini"
    }
}

pub fn provider_economics(provider: &str) -> ProviderEconomics {
    let norm = normalize_provider(provider);
    let saved_rate = crate::economics::blended_provider_usd_per_mtok(norm);
    match norm {
        "claude" => ProviderEconomics {
            label: "Claude Code",
            saved_usd_per_1m: saved_rate,
            review_usd_per_1m: saved_rate * 1.15,
            min_win_rate: 0.82,
        },
        "codex" => ProviderEconomics {
            label: "Codex",
            saved_usd_per_1m: saved_rate,
            review_usd_per_1m: saved_rate * 1.15,
            min_win_rate: 0.74,
        },
        _ => ProviderEconomics {
            label: "Antigravity / Gemini",
            saved_usd_per_1m: saved_rate,
            review_usd_per_1m: saved_rate * 1.15,
            min_win_rate: 0.78,
        },
    }
}

pub fn all_level_specs() -> Vec<LevelSpec> {
    (0..=4).map(level_spec).collect()
}

pub fn level_spec(level: u8) -> LevelSpec {
    match level.min(4) {
        0 => LevelSpec {
            level: 0,
            code: "L0".into(),
            name_pt: "Micro-cirúrgico".into(),
            max_files: 1,
            max_file_lines: 250,
            max_spec_chars: 2000,
            sla_secs: 90,
            verify_required: false,
            examples_pt: "mocks, JSON i18n, helpers curtos".into(),
        },
        1 => LevelSpec {
            level: 1,
            code: "L1".into(),
            name_pt: "Padrão Seguro".into(),
            max_files: 2,
            max_file_lines: 450,
            max_spec_chars: 2800,
            sla_secs: 135,
            verify_required: false,
            examples_pt: "testes unitários, tipos, ajustes focados".into(),
        },
        2 => LevelSpec {
            level: 2,
            code: "L2".into(),
            name_pt: "Fatia Média".into(),
            max_files: 3,
            max_file_lines: 700,
            max_spec_chars: 4000,
            sla_secs: 165,
            verify_required: false,
            examples_pt: "componente UI + hook + teste, refactor localizado".into(),
        },
        3 => LevelSpec {
            level: 3,
            code: "L3".into(),
            name_pt: "Multi-arquivo Guiado".into(),
            max_files: 4,
            max_file_lines: 1000,
            max_spec_chars: 5600,
            sla_secs: 195,
            verify_required: true,
            examples_pt: "endpoint + schema + testes + UI (com verify_cmd)".into(),
        },
        _ => LevelSpec {
            level: 4,
            code: "L4".into(),
            name_pt: "Execução Pesada".into(),
            max_files: 5,
            max_file_lines: 1400,
            max_spec_chars: 7500,
            sla_secs: 225,
            verify_required: true,
            examples_pt: "feature multi-módulo completa (verify_cmd obrigatório)".into(),
        },
    }
}

/// Infers which autonomy level (0..=4) a Work Order actually exercised based on its real size.
pub fn infer_task_level(files_count: usize, max_file_lines: usize, spec_chars: usize) -> u8 {
    let mut lvl = 0u8;
    if files_count >= 5 || max_file_lines > 1000 || spec_chars > 5600 {
        lvl = 4;
    } else if files_count >= 4 || max_file_lines > 700 || spec_chars > 4000 {
        lvl = 3;
    } else if files_count >= 3 || max_file_lines > 450 || spec_chars > 2800 {
        lvl = 2;
    } else if files_count >= 2 || max_file_lines > 250 || spec_chars > 1400 {
        lvl = 1;
    }
    lvl
}

fn active_ai_sessions_fast() -> usize {
    crate::warm_cache::get("agora")
        .and_then(|hit| serde_json::from_value::<crate::agora::AgoraSnapshot>(hit.value).ok())
        .map(|ag| {
            ag.projects
                .iter()
                .flat_map(|p| p.sessions.iter())
                .filter(|s| s.state == "working" || s.state == "needs_attention")
                .count()
        })
        .unwrap_or(0)
}

/// Samples current hardware vs User Resource Budget Envelope (0ms after one-time CPU baseline)
/// and appends to the rolling ring buffer for GPU Idle Opportunity tracking.
pub fn sample_envelope(cfg: &EquinoxConfig, push_to_ring: bool) -> BudgetEnvelopeStatus {
    let hw = config::detect_hardware();
    let cpu_load_pct = config::sample_cpu_load_pct(false);
    let ram_total_gb = ((hw.ram_total_mb as f32 / 1024.0) * 10.0).round() / 10.0;
    let ram_free_gb = ((hw.ram_available_mb as f32 / 1024.0) * 10.0).round() / 10.0;
    let ram_used_mb = hw.ram_total_mb.saturating_sub(hw.ram_available_mb);
    let ram_used_pct = if hw.ram_total_mb > 0 {
        (((ram_used_mb as f32 / hw.ram_total_mb as f32) * 100.0).round() as u8).min(100)
    } else {
        0
    };

    let (gpu_util_pct, vram_used_pct, vram_used_gb, vram_total_gb, vram_free_gb) =
        if let Some(ref g) = hw.gpu {
            let vpct = if g.vram_total_mb > 0 {
                (((g.vram_used_mb as f32 / g.vram_total_mb as f32) * 100.0).round() as u8).min(100)
            } else {
                0
            };
            (
                Some(g.utilization_pct.min(100) as u8),
                Some(vpct),
                Some(((g.vram_used_mb as f32 / 1024.0) * 10.0).round() / 10.0),
                Some(((g.vram_total_mb as f32 / 1024.0) * 10.0).round() / 10.0),
                Some(((g.vram_free_mb as f32 / 1024.0) * 10.0).round() / 10.0),
            )
        } else {
            (None, None, None, None, None)
        };

    let active_ai_sessions = active_ai_sessions_fast();
    let local_queue_busy = !crate::worker::queue_is_empty();
    let b = &cfg.resource_budget;

    // P2 + M-03 Placement-Aware VRAM Isolation: ONLY drop RAM floor to 0.7 GB when the active coder model
    // is NOT a Magnitude endpoint, is classified `ModelPlacement::VramOnly` with 0 MiB estimated RAM spill,
    // AND free VRAM has comfortable headroom above the estimated model footprint!
    let coder_cfg = cfg.local_engine.for_coder_role();
    let vram_total_mb = hw.gpu.as_ref().map(|g| g.vram_total_mb);
    let model_placement = cfg.estimated_model_placement(vram_total_mb);
    let estimated_spill_mb = cfg.estimated_ram_spill_mb(vram_total_mb);
    let estimated_ram_spill_gb = ((estimated_spill_mb as f32 / 1024.0) * 10.0).round() / 10.0;
    let is_magnitude_coder = config::LocalEngineConfig::is_magnitude_endpoint(&coder_cfg.endpoint);
    let pure_vram_model = hw.gpu.is_some()
        && !is_magnitude_coder
        && model_placement == config::ModelPlacement::VramOnly
        && estimated_spill_mb == 0
        && vram_free_gb.unwrap_or(0.0) >= 2.2;

    let mut blocking_reasons: Vec<String> = Vec::new();
    let effective_ram_floor = if pure_vram_model {
        b.min_free_ram_gb.min(0.7)
    } else {
        b.min_free_ram_gb
    };
    if ram_free_gb < effective_ram_floor {
        blocking_reasons.push(format!(
            "RAM livre ({ram_free_gb:.1} GB) abaixo do piso ({effective_ram_floor:.1} GB)"
        ));
    }
    if let Some(vp) = vram_used_pct {
        if vp > b.max_vram_pct {
            blocking_reasons.push(format!("VRAM em {vp}% (teto {}%)", b.max_vram_pct));
        }
    }
    let recent_cpu_sustained_high = if cpu_load_pct > b.max_cpu_pct {
        if let Ok(ring) = telemetry_ring().lock() {
            let high_prev = ring
                .iter()
                .rev()
                .take(3)
                .filter(|s| s.cpu_load_pct > b.max_cpu_pct)
                .count();
            high_prev >= 2
        } else {
            true
        }
    } else {
        false
    };
    let discrete_gpu_free = hw.gpu.is_some()
        && vram_used_pct.map(|vp| vp <= b.max_vram_pct).unwrap_or(true)
        && gpu_util_pct.map(|gu| gu <= b.max_gpu_util_pct).unwrap_or(true);
    if !pure_vram_model && cpu_load_pct > b.max_cpu_pct && (!discrete_gpu_free || recent_cpu_sustained_high) {
        blocking_reasons.push(format!("CPU em {cpu_load_pct}% (teto {}%)", b.max_cpu_pct));
    }
    if !local_queue_busy {
        if let Some(gu) = gpu_util_pct {
            if gu > b.max_gpu_util_pct {
                blocking_reasons.push(format!(
                    "GPU ocupada externamente em {gu}% (teto {}%)",
                    b.max_gpu_util_pct
                ));
            }
        }
    }

    let within_budget = blocking_reasons.is_empty();
    let blocking_reason_pt = if blocking_reasons.is_empty() {
        None
    } else {
        Some(blocking_reasons.join(" · "))
    };

    // Headroom score 0..=100 representing how comfortably we sit inside the user's resource limits
    let ram_margin = if ram_total_gb > effective_ram_floor {
        ((ram_free_gb - effective_ram_floor) / (ram_total_gb - effective_ram_floor).max(1.0))
            .clamp(0.0, 1.0)
    } else if ram_free_gb >= effective_ram_floor {
        1.0
    } else {
        0.0
    };
    let cpu_margin = if b.max_cpu_pct > 0 {
        (1.0 - (cpu_load_pct as f32 / b.max_cpu_pct as f32)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let vram_margin = match vram_used_pct {
        Some(vp) if b.max_vram_pct > 0 => {
            (1.0 - (vp as f32 / b.max_vram_pct as f32)).clamp(0.0, 1.0)
        }
        _ => 0.8,
    };
    let gpu_margin = match gpu_util_pct {
        Some(gu) if b.max_gpu_util_pct > 0 && !local_queue_busy => {
            (1.0 - (gu as f32 / b.max_gpu_util_pct as f32)).clamp(0.0, 1.0)
        }
        _ => 0.85,
    };
    let headroom_pct = if within_budget {
        let weighted = if pure_vram_model {
            vram_margin * 0.55 + gpu_margin * 0.35 + ram_margin * 0.10
        } else {
            ram_margin * 0.30 + vram_margin * 0.30 + cpu_margin * 0.25 + gpu_margin * 0.15
        };
        ((weighted * 100.0).round() as u8).clamp(5, 100)
    } else {
        0
    };

    let now = Utc::now().to_rfc3339();
    if push_to_ring {
        if let Ok(mut ring) = telemetry_ring().lock() {
            ring.push_back(ResourceTelemetrySample {
                captured_at: now.clone(),
                gpu_util_pct,
                vram_used_pct,
                vram_free_gb,
                ram_free_gb,
                ram_used_pct,
                cpu_load_pct,
                active_ai_sessions,
                local_queue_busy,
                within_budget,
                headroom_pct,
            });
            while ring.len() > MAX_TELEMETRY_SAMPLES {
                ring.pop_front();
            }
        }
    }

    let gpu_idle_opportunity_pct = compute_idle_opportunity_pct(
        active_ai_sessions,
        local_queue_busy,
        within_budget,
        headroom_pct,
    );

    let gpu_u = gpu_util_pct.unwrap_or(0);
    let load_level = if !within_budget || gpu_u >= 65 || ram_used_pct >= 85 || cpu_load_pct >= 75 {
        "heavy"
    } else if gpu_u >= 25 || ram_used_pct >= 70 || cpu_load_pct >= 42 || active_ai_sessions >= 2 {
        "moderate"
    } else {
        "calm"
    }
    .to_string();

    let summary_pt = if let Some(ref reason) = blocking_reason_pt {
        format!("Escalada pausada — {reason}.")
    } else if gpu_idle_opportunity_pct >= 50 && active_ai_sessions > 0 {
        format!(
            "Dentro do limite ({headroom_pct}% folga) · GPU livre em {gpu_idle_opportunity_pct}% do tempo com {active_ai_sessions} IA(s) ativa(s) — espaço pronto para absorver mais complexidade."
        )
    } else {
        format!(
            "Dentro do envelope ({headroom_pct}% folga · {ram_free_gb:.1} GB RAM livre · CPU {cpu_load_pct}%)."
        )
    };

    BudgetEnvelopeStatus {
        captured_at: now,
        adaptive_enabled: b.adaptive_enabled,
        preset: b.preset.clone(),
        within_budget,
        headroom_pct,
        gpu_idle_opportunity_pct,
        blocking_reason_pt,
        ram_free_gb,
        ram_total_gb,
        ram_used_pct,
        vram_used_pct,
        vram_used_gb,
        vram_total_gb,
        gpu_util_pct,
        cpu_load_pct,
        active_ai_sessions,
        local_queue_busy,
        load_level,
        summary_pt,
        model_placement,
        estimated_ram_spill_gb,
    }
}

fn compute_idle_opportunity_pct(
    cur_ai_sessions: usize,
    cur_queue_busy: bool,
    cur_within_budget: bool,
    cur_headroom: u8,
) -> u8 {
    if let Ok(ring) = telemetry_ring().lock() {
        if ring.len() >= 3 {
            let active_samples: Vec<&ResourceTelemetrySample> =
                ring.iter().filter(|s| s.active_ai_sessions > 0).collect();
            let base: Vec<&ResourceTelemetrySample> = if !active_samples.is_empty() {
                active_samples
            } else {
                ring.iter().collect()
            };
            let opp = base
                .iter()
                .filter(|s| !s.local_queue_busy && s.within_budget)
                .count();
            return (((opp as f64 / base.len() as f64) * 100.0).round() as u8).min(100);
        }
    }
    if cur_within_budget && !cur_queue_busy {
        if cur_ai_sessions > 0 {
            cur_headroom.max(60)
        } else {
            cur_headroom
        }
    } else {
        0
    }
}

pub fn telemetry_history() -> Vec<ResourceTelemetrySample> {
    telemetry_ring()
        .lock()
        .map(|r| r.iter().cloned().collect())
        .unwrap_or_default()
}

#[inline]
fn canonical_rework_tokens(lines: usize) -> f64 {
    ((lines.max(20) as f64) * 24.0 + 1600.0).min(14_000.0)
}

/// Computes gross savings, spec+review overhead, rework penalty, energy cost, and honest Net ROI.
pub fn compute_trajectory_economics(
    provider: &str,
    frontier_tokens_saved: i64,
    spec_chars: usize,
    diff_lines: i64,
    duration_ms: i64,
    succeeded: bool,
    rework_detected: bool,
    rework_lines_est: usize,
    kwh_usd: f64,
) -> (f64, f64, f64, f64, f64) {
    let pe = provider_economics(provider);
    let gross_saved_usd = if succeeded && frontier_tokens_saved > 0 {
        (frontier_tokens_saved as f64 / 1_000_000.0) * pe.saved_usd_per_1m
    } else {
        0.0
    };

    // Frontier ALWAYS spends tokens formulating the spec + reviewing the returned diff/verification output
    let spec_tokens = ((spec_chars as f64) / 3.8).max(180.0);
    let review_tokens = ((diff_lines.max(0) as f64) * 14.0 + 380.0).min(8000.0);
    let spec_review_cost_usd = ((spec_tokens + review_tokens) / 1_000_000.0) * pe.review_usd_per_1m;

    // Rework penalty: either local worker failed (frontier must redo it) or frontier edited same file right after
    let rework_cost_usd = if !succeeded {
        let redo_tokens = (spec_tokens * 1.4 + 2400.0).max(2800.0);
        (redo_tokens / 1_000_000.0) * pe.review_usd_per_1m
    } else if rework_detected {
        let fix_tokens = canonical_rework_tokens(rework_lines_est);
        (fix_tokens / 1_000_000.0) * pe.review_usd_per_1m
    } else {
        0.0
    };

    // ~220W average GPU draw during inference
    let hours = (duration_ms.max(1000) as f64) / 3_600_000.0;
    let energy_cost_usd = hours * 0.22 * kwh_usd.max(0.0);

    // Canonical integer $0.0001 micro-unit arithmetic so gross - review - rework - energy == net EXACTLY
    let g_u4 = to_u4(gross_saved_usd);
    let rev_u4 = to_u4(spec_review_cost_usd);
    let rew_u4 = to_u4(rework_cost_usd);
    let en_u4 = to_u4(energy_cost_usd);
    let net_u4 = g_u4 - rev_u4 - rew_u4 - en_u4;
    (
        from_u4(g_u4),
        from_u4(rev_u4),
        from_u4(rew_u4),
        from_u4(en_u4),
        from_u4(net_u4),
    )
}

#[inline]
fn to_u4(v: f64) -> i64 {
    (v * 10_000.0).round() as i64
}

#[inline]
fn from_u4(u: i64) -> f64 {
    (u as f64) / 10_000.0
}

fn round4(v: f64) -> f64 {
    from_u4(to_u4(v))
}

fn default_profile(provider: &str, local_model: &str) -> AdaptiveProfileRow {
    AdaptiveProfileRow {
        provider: normalize_provider(provider).to_string(),
        local_model: local_model.to_string(),
        current_level: 1,
        sweet_spot_level: None,
        probe_level: None,
        manual_override_level: None,
        consecutive_wins: 0,
        consecutive_losses: 0,
        probe_wins: 0,
        total_runs: 0,
        total_net_roi_usd: 0.0,
        last_transition_reason: "Baseline L1 (padrão seguro) pronto para calibrar com uso real."
            .to_string(),
        cooldown_until: None,
        updated_at: Utc::now().to_rfc3339(),
    }
}

fn max_hint_file_lines(repo_path: &str, files_hint: &[String]) -> usize {
    let repo = Path::new(repo_path);
    let mut max_lines = 0usize;
    for hint in files_hint {
        let p = Path::new(hint);
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            repo.join(hint)
        };
        if full.is_file() {
            if let Ok(txt) = std::fs::read_to_string(&full) {
                max_lines = max_lines.max(txt.lines().count());
            }
        }
    }
    max_lines
}

/// Records a completed local Work Order into the real-world trajectory log AND updates
/// the `(provider, local_model)` AIMD Auto-Dialer state machine.
/// M16-08 + M17-05: Prefers the originating typed `wo.failure_category` assigned at the failure
/// site (persisted in SQLite), falling back to legacy prose heuristics ONLY for older rows with
/// `failure_category == None`, so infrastructure, verification-queue exhaustion, RAM/VRAM envelope,
/// and scope-gate rejections NEVER unfairly penalize AIMD model quality!
pub use crate::db::WorkOrderFailureCategory;

fn classify_work_order_failure(wo: &WorkOrder) -> WorkOrderFailureCategory {
    if let Some(cat) = wo.failure_category {
        return cat;
    }
    let err = wo.error.as_deref().unwrap_or("").to_ascii_lowercase();
    if err.contains("gate de escopo") {
        return WorkOrderFailureCategory::ScopeGate;
    }
    if err.contains("offline")
        || err.contains("failed calling local llm")
        || err.contains("local llm error http 5")
        || err.contains("local llm error http 404")
        || err.contains("local llm error http 503")
        || err.contains("error sending request")
        || err.contains("connection refused")
        || err.contains("connection reset")
        || err.contains("broken pipe")
        || err.contains("failed to spawn")
        || err.contains("exited early")
        || err.contains("ram livre")
        || err.contains("vram")
        || err.contains("envelope de recursos")
        || err.contains("bloqueou inferência")
        || err.contains("bloqueou destino")
        || err.contains("bloqueou redirecionamento")
        || err.contains("fila de verificação")
        || err.contains("fila da verificação")
        || err.contains("git worktree")
        || err.contains("repository path does not exist")
    {
        return WorkOrderFailureCategory::Infrastructure;
    }
    WorkOrderFailureCategory::ModelQuality
}

fn is_unverified_succeeded_wo(wo: &WorkOrder) -> bool {
    matches!(wo.status.as_str(), "succeeded" | "applied") && wo.verify_passed.is_none()
}

fn is_neutral_unverified_row(t: &AdaptiveTrajectoryRow) -> bool {
    t.verify_passed.is_none()
        && !t.rework_detected
        && to_u4(t.gross_saved_usd) == 0
        && to_u4(t.spec_review_cost_usd) == 0
        && to_u4(t.rework_cost_usd) == 0
        && to_u4(t.energy_cost_usd) == 0
        && to_u4(t.net_roi_usd) == 0
}

/// Atomically opens an automatic `L1` recovery probe for a provider trapped at `L0` when the local GPU
/// has been idle while frontier AIs are actively coding (respecting manual overrides & cooldowns).
pub fn maybe_open_idle_recovery_probe(
    db: &Db,
    cfg: &EquinoxConfig,
    provider: &str,
    idle_mins: u64,
) -> bool {
    if !cfg.resource_budget.allow_probe_when_idle
        || idle_mins < 6
        || cfg.resource_budget.max_level_cap < 1
    {
        return false;
    }
    let prov = normalize_provider(provider);
    let model = cfg.local_engine.coder_model_name().to_string();
    if model.trim().is_empty() {
        return false;
    }
    let now_str = Utc::now().to_rfc3339();
    let reason = format!(
        "GPU livre há {idle_mins}m com IA ativa — sonda automática L1 aberta para retomar offload."
    );
    db.try_open_idle_recovery_probe_atomic(prov, &model, &reason, &now_str)
        .unwrap_or(false)
}

pub fn record_work_order_outcome(db: &Db, cfg: &EquinoxConfig, wo: &WorkOrder) {
    if wo.assigned_engine != "local" {
        return;
    }
    if !matches!(wo.status.as_str(), "succeeded" | "applied" | "failed") {
        return;
    }
    if wo.status == "failed" && classify_work_order_failure(wo) != WorkOrderFailureCategory::ModelQuality {
        return;
    }

    let provider = normalize_provider(&wo.requested_by);
    let model = if wo.local_model.trim().is_empty() {
        cfg.local_engine.coder_model_name()
    } else {
        wo.local_model.as_str()
    };
    if model.trim().is_empty() {
        return;
    }

    let env = sample_envelope(cfg, false);
    let max_lines = max_hint_file_lines(&wo.repo_path, &wo.files_hint);
    let files_count = wo.files_hint.len().max(1);
    let inferred_lvl = infer_task_level(files_count, max_lines, wo.spec.len());

    // Respect active profile level if the task fell within it, or credit higher level if task actually exercised it
    let mut profile = db
        .get_adaptive_profile(provider, model)
        .ok()
        .flatten()
        .unwrap_or_else(|| default_profile(provider, model));
    let task_level = inferred_lvl.max(profile.current_level.min(inferred_lvl + 1));

    let verified_ok =
        matches!(wo.status.as_str(), "succeeded" | "applied") && wo.verify_passed == Some(true);
    let applied = wo.status == "applied" || (wo.status == "succeeded" && !wo.use_worktree);
    let existing = db.get_adaptive_trajectory_by_wo(&wo.id).ok().flatten();
    // Codex R49 P2 #4: Reload the authoritative `work_orders` row so a stale in-memory `wo`
    // snapshot (loaded before a concurrent rework penalty!) can NEVER resurrect a pre-penalty
    // `quality_score` during `record_work_order_outcome`!
    let live_wo = db.get_work_order(&wo.id).ok().flatten();
    let already_rework = existing.as_ref().map(|e| e.rework_detected).unwrap_or(false);
    let mut effective_quality_score = if already_rework {
        match live_wo.as_ref() {
            Some(live) => live.quality_score,
            None => wo.quality_score,
        }
    } else {
        wo.quality_score
    };
    if already_rework {
        if let Some(ex) = existing.as_ref() {
            effective_quality_score = effective_quality_score.min(ex.quality_score);
        }
    }
    let first_pass_ok =
        verified_ok && (effective_quality_score == 0 || effective_quality_score >= 70);
    let rework_reason = existing.as_ref().and_then(|e| e.rework_reason.clone());
    let is_neutral_unverified = is_unverified_succeeded_wo(wo) && !already_rework;

    let diff_lines = (wo.diff_lines_added + wo.diff_lines_removed).max(15);
    let realized_tokens = crate::db::realized_work_order_tokens_saved(
        &wo.status,
        wo.verify_passed,
        wo.frontier_tokens_saved,
    );
    // M13-07: Use the exact canonical rework line resolver everywhere so outcome re-recording
    // NEVER overwrites observed rework size with the original work-order diff size!
    let observed_rework_lines = extract_rework_lines_from_reason(rework_reason.as_deref())
        .unwrap_or(diff_lines as usize);
    let (gross, review, rework, energy, net_roi) = if is_neutral_unverified {
        (0.0, 0.0, 0.0, 0.0, 0.0)
    } else {
        compute_trajectory_economics(
            provider,
            realized_tokens,
            wo.spec.len(),
            diff_lines,
            wo.duration_ms,
            verified_ok,
            already_rework,
            observed_rework_lines,
            cfg.economics.electricity_kwh_usd,
        )
    };

    let row = AdaptiveTrajectoryRow {
        id: existing
            .as_ref()
            .map(|e| e.id.clone())
            .unwrap_or_else(|| format!("trj_{}", &Uuid::new_v4().simple().to_string()[..10])),
        work_order_id: wo.id.clone(),
        provider: provider.to_string(),
        local_model: model.to_string(),
        level: task_level,
        task_category: wo.task_category.clone(),
        repo_path: wo.repo_path.clone(),
        files: wo.files_hint.clone(),
        files_count,
        spec_chars: wo.spec.len(),
        duration_ms: wo.duration_ms,
        quality_score: effective_quality_score,
        verify_passed: wo.verify_passed,
        applied,
        first_pass_ok: first_pass_ok && !already_rework,
        rework_detected: already_rework,
        rework_reason,
        gross_saved_usd: gross,
        spec_review_cost_usd: review,
        rework_cost_usd: rework,
        energy_cost_usd: energy,
        net_roi_usd: net_roi,
        system_load_level: env.load_level.clone(),
        gpu_util_pct: env.gpu_util_pct,
        ram_used_pct: env.ram_used_pct,
        cpu_load_pct: env.cpu_load_pct,
        created_at: wo
            .finished_at
            .clone()
            .unwrap_or_else(|| wo.created_at.clone()),
    };

    let _ = db.upsert_adaptive_trajectory(&row);
    recompute_profile_after_event(
        db,
        cfg,
        &mut profile,
        &row,
        &env,
        existing.is_some(),
        is_neutral_unverified,
    );
    let _ = db.upsert_adaptive_profile(&profile);
    crate::warm_cache::mark_stale_prefix("adaptive");
}

/// Called right after `equinox_apply_work_order` succeeds cleanly — marks `applied = true`
/// and refreshes the `(provider, local_model)` trajectory confirmation.
pub fn record_work_order_applied(db: &Db, cfg: &EquinoxConfig, wo: &WorkOrder) {
    record_work_order_outcome(db, cfg, wo);
}

/// Automatic Rework Detector called in <1ms from `hooks::handle_pre_tool` whenever a frontier AI
/// directly edits a file. If a local Work Order in the SAME repository touched the same file within
/// `REWORK_WINDOW_SECS` for the same provider, we record the honest review/rework cost into Auto-Dialer!
#[cfg(test)]
pub fn record_possible_rework(
    db: &Db,
    cfg: &EquinoxConfig,
    provider_raw: &str,
    target_paths: &[String],
    changed_lines: usize,
) -> usize {
    record_possible_rework_in_repo(db, cfg, provider_raw, None, target_paths, changed_lines)
}

/// Codex R36 P2 #11: Canonicalize a path (or its deepest existing ancestor + relative suffix) into
/// forward-slash normalized form (lowercased on Windows, stripping `\\?\` verbatim prefix) so
/// repository-scoped rework matching NEVER collides across different repos sharing `src/lib.rs`!
fn normalize_canonical_abs_path(p: &std::path::Path) -> String {
    let resolved = if let Ok(c) = std::fs::canonicalize(p) {
        c
    } else {
        // Walk up to deepest existing ancestor so non-existent/renamed targets still resolve symlinks & drive casing.
        let mut cur = p.to_path_buf();
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        loop {
            if let Ok(c) = std::fs::canonicalize(&cur) {
                let mut rebuilt = c;
                for seg in tail.into_iter().rev() {
                    rebuilt.push(seg);
                }
                break rebuilt;
            }
            let Some(name) = cur.file_name().map(|n| n.to_os_string()) else {
                break p.to_path_buf();
            };
            tail.push(name);
            if !cur.pop() {
                break p.to_path_buf();
            }
        }
    };
    lexically_normalize_slashes(&resolved.to_string_lossy())
}

fn normalize_rel_path_for_rework(raw: &str) -> String {
    // Codex R40 P2 #5: Preserve verbatim leading/trailing whitespace so distinct Unix filenames
    // like `"src/a.rs"` and `"src/a.rs "` are NEVER conflated!
    lexically_normalize_slashes(raw)
}

fn is_absolute_path_str(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    std::path::Path::new(raw).is_absolute()
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'/' || bytes[2] == b'\\'))
}

fn lexically_normalize_slashes(raw: &str) -> String {
    // Codex R39 P2: Restrict `\` -> `/` separator conversion strictly to Windows so distinct
    // POSIX filenames like `src/a\b.rs` vs `src/a/b.rs` can NEVER collide!
    #[cfg(windows)]
    let s_owned = raw.replace('\\', "/");
    #[cfg(not(windows))]
    let s_owned = raw.to_string();
    let s = s_owned.strip_prefix("//?/").unwrap_or(&s_owned);
    let (prefix, rest) = if let Some(after) = s.strip_prefix("//") {
        ("//", after)
    } else if s.as_bytes().len() >= 2
        && s.as_bytes()[0].is_ascii_alphabetic()
        && s.as_bytes()[1] == b':'
    {
        (&s[..2], s[2..].trim_start_matches('/'))
    } else if let Some(after) = s.strip_prefix('/') {
        ("/", after)
    } else {
        ("", s)
    };
    let mut stack: Vec<&str> = Vec::new();
    for seg in rest.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if !stack.is_empty() && stack.last() != Some(&"..") {
                    stack.pop();
                } else if prefix.is_empty() {
                    stack.push("..");
                }
            }
            other => stack.push(other),
        }
    }
    let joined = stack.join("/");
    let out = if prefix == "/" {
        if joined.is_empty() {
            "/".to_string()
        } else {
            format!("/{joined}")
        }
    } else if prefix == "//" {
        format!("//{joined}")
    } else if !prefix.is_empty() {
        if joined.is_empty() {
            prefix.to_string()
        } else {
            format!("{prefix}/{joined}")
        }
    } else {
        joined
    };
    let trimmed = out.trim_end_matches('/');
    #[cfg(windows)]
    {
        trimmed.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        trimmed.to_string()
    }
}

/// Resolves whether a hook target matches a trajectory's file list STRICTLY within the trajectory's
/// canonical repository boundary (preventing cross-repository false penalties or duplicate suppression!).
fn trajectory_overlaps_targets(
    trj_repo_path: &str,
    trj_files: &[String],
    hook_cwd: Option<&std::path::Path>,
    raw_targets: &[String],
) -> bool {
    // Codex R40 P2 #5: Do NOT strip leading/trailing whitespace from paths so POSIX filenames or
    // repo roots containing spaces (e.g. `"src/a.rs "` vs `"src/a.rs"`) NEVER alias each other!
    let trj_repo_norm = (!trj_repo_path.is_empty())
        .then(|| normalize_canonical_abs_path(std::path::Path::new(trj_repo_path)));

    let trj_rel_files: Vec<String> = trj_files
        .iter()
        .filter_map(|f| {
            if f.is_empty() {
                return None;
            }
            if is_absolute_path_str(f) {
                let f_abs = normalize_canonical_abs_path(std::path::Path::new(f));
                if let Some(ref repo_norm) = trj_repo_norm {
                    let pref = format!("{repo_norm}/");
                    if let Some(rel) = f_abs.strip_prefix(&pref) {
                        return Some(normalize_rel_path_for_rework(rel));
                    }
                }
                Some(f_abs)
            } else {
                Some(normalize_rel_path_for_rework(f))
            }
        })
        .filter(|s| !s.is_empty())
        .collect();
    if trj_rel_files.is_empty() {
        return false;
    }

    for raw_t in raw_targets {
        if raw_t.is_empty() {
            continue;
        }
        let tp = std::path::Path::new(raw_t);
        let target_abs: Option<String> = if is_absolute_path_str(raw_t) {
            Some(normalize_canonical_abs_path(tp))
        } else {
            hook_cwd
                .filter(|cwd| !cwd.as_os_str().is_empty())
                .map(|cwd| normalize_canonical_abs_path(&cwd.join(tp)))
        };

        match (trj_repo_norm.as_deref(), target_abs.as_deref()) {
            (Some(repo_norm), Some(abs_t)) => {
                // Both repo and target have canonical absolute paths: target MUST reside inside
                // `repo_norm` and match the exact repository-relative path!
                let pref = format!("{repo_norm}/");
                let Some(rel_t_raw) = abs_t.strip_prefix(&pref) else {
                    continue;
                };
                let rel_t = normalize_rel_path_for_rework(rel_t_raw);
                if !rel_t.is_empty() && trj_rel_files.iter().any(|f| f == &rel_t) {
                    return true;
                }
            }
            (Some(_), None) => {
                // Unanchored relative target without `hook_cwd` — fail closed to prevent
                // cross-repository false penalties or duplicate suppression.
                continue;
            }
            (None, _) => {
                let rel_t = normalize_rel_path_for_rework(raw_t);
                if !rel_t.is_empty() && trj_rel_files.iter().any(|f| f == &rel_t) {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(test)]
pub fn record_possible_rework_in_repo(
    db: &Db,
    cfg: &EquinoxConfig,
    provider_raw: &str,
    hook_cwd: Option<&std::path::Path>,
    target_paths: &[String],
    changed_lines: usize,
) -> usize {
    record_possible_rework_in_repo_with_edits(
        db,
        cfg,
        provider_raw,
        hook_cwd,
        &[],
        target_paths,
        changed_lines,
    )
}

/// Codex R45 P2 #9 + R46 P2 #9: Repo-scoped rework detector that consumes logical per-file edits
/// (`TargetFileEdit`) individually so multi-file patches charge each Work Order strictly for the
/// files it owns, rename/move aliases (`*** Move to:`) are counted ONCE (never doubled!), and
/// exact Unix filenames (including trailing whitespace) are NEVER aliased!
pub fn record_possible_rework_in_repo_with_edits(
    db: &Db,
    cfg: &EquinoxConfig,
    provider_raw: &str,
    hook_cwd: Option<&std::path::Path>,
    target_file_edits: &[crate::hooks::TargetFileEdit],
    fallback_target_paths: &[String],
    fallback_changed_lines: usize,
) -> usize {
    let mut remaining_edits: Vec<crate::hooks::TargetFileEdit> = if !target_file_edits.is_empty() {
        target_file_edits.to_vec()
    } else {
        if fallback_changed_lines < 4 {
            return 0;
        }
        fallback_target_paths
            .iter()
            .map(|p| crate::hooks::TargetFileEdit {
                aliases: vec![p.clone()],
                changed_lines: fallback_changed_lines,
            })
            .collect()
    };
    if remaining_edits.is_empty() {
        return 0;
    }
    let total_lines: usize = remaining_edits.iter().map(|e| e.changed_lines).sum();
    if total_lines < 4 {
        return 0;
    }
    let provider = normalize_provider(provider_raw);
    let recent = match db.list_adaptive_trajectory(25) {
        Ok(r) => r,
        Err(_) => return 0,
    };
    let now = Utc::now();

    let mut caught = 0usize;
    for mut trj in recent {
        if remaining_edits.is_empty() {
            break;
        }
        if trj.provider != provider {
            continue;
        }
        // Only consider trajectories that succeeded on first pass (either still eligible OR already
        // claimed for rework) AND actually landed in the user's checkout (applied isolated worktree
        // OR in-place succeeded WO — Codex R37 P2 #10: NEVER penalize an unapplied isolated worktree
        // whose patch has not reached the user's checkout!).
        if !trj.first_pass_ok && !trj.rework_detected {
            continue;
        }
        let landed_in_checkout = trj.applied
            || db
                .get_work_order(&trj.work_order_id)
                .ok()
                .flatten()
                .map(|wo| wo.status == "applied" || (wo.status == "succeeded" && !wo.use_worktree))
                .unwrap_or(false);
        if !landed_in_checkout {
            continue;
        }
        let age_secs = chrono::DateTime::parse_from_rfc3339(&trj.created_at)
            .map(|dt| (now - dt.with_timezone(&Utc)).num_seconds())
            .unwrap_or(i64::MAX);
        if age_secs < 0 || age_secs > REWORK_WINDOW_SECS {
            continue;
        }
        let mut matched_any = false;
        let mut matched_lines = 0usize;
        let mut still_unmatched = Vec::with_capacity(remaining_edits.len());
        for edit in remaining_edits {
            if trajectory_overlaps_targets(&trj.repo_path, &trj.files, hook_cwd, &edit.aliases) {
                matched_any = true;
                matched_lines = matched_lines.saturating_add(edit.changed_lines);
            } else {
                still_unmatched.push(edit);
            }
        }
        remaining_edits = still_unmatched;
        if !matched_any {
            continue;
        }
        // Codex R34 P2 #7 + R44 P2 #8: This trajectory is the newest owner for the edit(s) just
        // removed from `remaining_edits`. If it was ALREADY claimed for rework (or if the edit to
        // its consumed files is a tiny <4-line surgical tweak), do NOT charge it (nor fall through).
        if trj.rework_detected || matched_lines < 4 {
            continue;
        }

        // Recompute honest economics with the ONE canonical rework formula + integer u4 arithmetic!
        let pe = provider_economics(provider);
        let trj_changed_lines = matched_lines;
        let fix_tokens = canonical_rework_tokens(trj_changed_lines);
        let rework_cost = round4((fix_tokens / 1_000_000.0) * pe.review_usd_per_1m);
        trj.rework_detected = true;
        trj.first_pass_ok = false;
        trj.rework_cost_usd = rework_cost;
        let g_u4 = to_u4(trj.gross_saved_usd);
        let rev_u4 = to_u4(trj.spec_review_cost_usd);
        let rew_u4 = to_u4(trj.rework_cost_usd);
        let en_u4 = to_u4(trj.energy_cost_usd);
        trj.net_roi_usd = from_u4(g_u4 - rev_u4 - rew_u4 - en_u4);
        trj.rework_reason = Some(format!(
            "{} reeditou o mesmo arquivo ({trj_changed_lines} linhas) {}s após o worker local.",
            pe.label, age_secs
        ));

        // Codex R33 P2 #8 + R34 P2 #5/#7 + R44 P2 #8: Atomically claim the first rework transition
        // (`rework_detected=0 AND first_pass_ok=1`) AND apply the quality-score penalty inside ONE
        // SQLite transaction. Matched file(s) were ALREADY consumed from `remaining_targets` so
        // lost/applying/errored claims NEVER fall through for those files, while other files still resolve!
        match db.claim_first_rework_and_penalize_work_order(&trj) {
            Ok(true) => {
                // Codex R48 P2 #5: Synchronize in-memory trajectory quality_score with the
                // penalized DB row before feeding `recompute_profile_after_event`.
                if let Ok(Some(fresh_trj)) = db.get_adaptive_trajectory_by_wo(&trj.work_order_id) {
                    trj.quality_score = fresh_trj.quality_score;
                } else {
                    trj.quality_score = (trj.quality_score - 28).clamp(0, 55);
                }
            }
            Ok(false) => continue,
            Err(e) => {
                tracing::warn!(
                    work_order_id = %trj.work_order_id,
                    error = %e,
                    "Falha de banco ao registrar retrabalho; preservando Work Orders anteriores para os arquivos atingidos"
                );
                continue;
            }
        }

        let mut profile = db
            .get_adaptive_profile(&trj.provider, &trj.local_model)
            .ok()
            .flatten()
            .unwrap_or_else(|| default_profile(&trj.provider, &trj.local_model));
        let env = sample_envelope(cfg, false);
        recompute_profile_after_event(db, cfg, &mut profile, &trj, &env, false, false);
        let _ = db.upsert_adaptive_profile(&profile);

        let _ = db.log_event(
            "adaptive_rework",
            provider,
            &format!(
                "Retrabalho detectado em L{} ({})",
                trj.level, trj.local_model
            ),
            trj.rework_reason.as_deref().unwrap_or(""),
            0,
            0,
        );
        caught += 1;
    }
    if caught > 0 {
        crate::warm_cache::mark_stale_prefix("adaptive");
    }
    caught
}

/// Normalizes historical adaptive trajectory rows against the authoritative verified-only
/// `work_orders` ledger & canonical pricing policy — shared across BOTH routing/AIMD and dashboard!
fn normalize_trajectory_rows(
    db: &Db,
    cfg: &EquinoxConfig,
    rows: &mut [AdaptiveTrajectoryRow],
) {
    if rows.is_empty() {
        return;
    }
    // M11-01: Zero arbitrary 50,000-row cap — fetch every referenced work order directly by ID (unlimited lifetime join!).
    let mut wo_lookup: HashMap<String, WorkOrder> = HashMap::with_capacity(rows.len());
    for t in rows.iter() {
        if !wo_lookup.contains_key(&t.work_order_id) {
            if let Ok(Some(wo)) = db.get_work_order(&t.work_order_id) {
                wo_lookup.insert(wo.id.clone(), wo);
            }
        }
    }
    for t in rows.iter_mut() {
        if let Some(wo) = wo_lookup.get(&t.work_order_id) {
            // Codex R35 P2 #7: Never normalize/overwrite trajectories belonging to transient
            // in-flight execution or Apply states (`queued`/`running`/`applying*`); wait until
            // the row settles (or orphan recovery restores `applying_pre -> succeeded`)!
            if matches!(
                wo.status.as_str(),
                "queued" | "running" | "applying" | "applying_pre" | "applying_post"
            ) {
                continue;
            }
            // Codex R37 P2 #11: Derive monotonic `applied` from the authoritative `work_orders`
            // row so a daemon crash between `finalize_applied_work_order` and `record_work_order_applied`
            // heals cleanly on startup reconciliation instead of leaving `applied=false` permanently!
            if wo.status == "applied" || (wo.status == "succeeded" && !wo.use_worktree) {
                t.applied = true;
            }
            if is_unverified_succeeded_wo(wo) && !t.rework_detected {
                t.verify_passed = None;
                // Codex R49 P2 #5: Always synchronize quality_score from the authoritative
                // `work_orders` row even for neutral unverified deliveries so stale trajectory
                // scores never skew dashboard quality averages!
                t.quality_score = wo.quality_score;
                t.first_pass_ok = false;
                t.gross_saved_usd = 0.0;
                t.spec_review_cost_usd = 0.0;
                t.rework_cost_usd = 0.0;
                t.energy_cost_usd = 0.0;
                t.net_roi_usd = 0.0;
            } else {
                let realized_tok = crate::db::realized_work_order_tokens_saved(
                    &wo.status,
                    wo.verify_passed,
                    wo.frontier_tokens_saved,
                );
                let verified_ok = matches!(wo.status.as_str(), "succeeded" | "applied")
                    && wo.verify_passed == Some(true);
                let diff_lines = (wo.diff_lines_added + wo.diff_lines_removed).max(15);
                // M12-05: Use the EXACT persisted rework line count from `t.rework_reason` (e.g. "(35 linhas)")
                // instead of substituting the original work-order diff size during reconstruction!
                let observed_rework_lines =
                    extract_rework_lines_from_reason(t.rework_reason.as_deref())
                        .unwrap_or(diff_lines as usize);
                let (gross, review, rework, energy, net_roi) = compute_trajectory_economics(
                    &t.provider,
                    realized_tok,
                    t.spec_chars,
                    diff_lines,
                    t.duration_ms,
                    verified_ok,
                    t.rework_detected,
                    observed_rework_lines,
                    cfg.economics.electricity_kwh_usd,
                );
                t.verify_passed = wo.verify_passed;
                // Codex R48 P2 #5: Synchronize historical trajectory quality_score from the
                // authoritative `work_orders` row so rework penalties never leave stale scores!
                t.quality_score = wo.quality_score;
                t.first_pass_ok = verified_ok
                    && !t.rework_detected
                    && (wo.quality_score == 0 || wo.quality_score >= 70);
                t.gross_saved_usd = gross;
                t.spec_review_cost_usd = review;
                t.rework_cost_usd = rework;
                t.energy_cost_usd = energy;
                t.net_roi_usd = net_roi;
            }
        } else if t.verify_passed != Some(true) {
            t.first_pass_ok = false;
            t.gross_saved_usd = 0.0;
            let rev_u4 = to_u4(t.spec_review_cost_usd);
            let rew_u4 = to_u4(t.rework_cost_usd);
            let en_u4 = to_u4(t.energy_cost_usd);
            t.spec_review_cost_usd = from_u4(rev_u4);
            t.rework_cost_usd = from_u4(rew_u4);
            t.energy_cost_usd = from_u4(en_u4);
            t.net_roi_usd = from_u4(-(rev_u4 + rew_u4 + en_u4));
        } else {
            let g_u4 = to_u4(t.gross_saved_usd);
            let rev_u4 = to_u4(t.spec_review_cost_usd);
            let rew_u4 = to_u4(t.rework_cost_usd);
            let en_u4 = to_u4(t.energy_cost_usd);
            t.gross_saved_usd = from_u4(g_u4);
            t.spec_review_cost_usd = from_u4(rev_u4);
            t.rework_cost_usd = from_u4(rew_u4);
            t.energy_cost_usd = from_u4(en_u4);
            t.net_roi_usd = from_u4(g_u4 - rev_u4 - rew_u4 - en_u4);
        }
    }
}

/// Persists canonical trajectory accounting (gross, review, rework, energy, net ROI, verify_passed, first_pass_ok)
/// directly into SQLite on daemon startup across the ENTIRE lifetime ledger (zero row cap!) so SQLite and runtime
/// agree to $0.0000 on every single row!
pub fn reconcile_adaptive_trajectories_in_db(db: &Db, cfg: &EquinoxConfig) -> usize {
    let Ok(orig) = db.list_all_adaptive_trajectory() else {
        return 0;
    };
    if orig.is_empty() {
        return 0;
    }
    let mut normalized = orig.clone();
    normalize_trajectory_rows(db, cfg, &mut normalized);
    let mut updated = 0usize;
    for (before, after) in orig.iter().zip(normalized.iter()) {
        let changed = before.verify_passed != after.verify_passed
            || before.applied != after.applied
            || before.quality_score != after.quality_score
            || before.first_pass_ok != after.first_pass_ok
            || to_u4(before.gross_saved_usd) != to_u4(after.gross_saved_usd)
            || to_u4(before.spec_review_cost_usd) != to_u4(after.spec_review_cost_usd)
            || to_u4(before.rework_cost_usd) != to_u4(after.rework_cost_usd)
            || to_u4(before.energy_cost_usd) != to_u4(after.energy_cost_usd)
            || to_u4(before.net_roi_usd) != to_u4(after.net_roi_usd);
        if changed && db.upsert_adaptive_trajectory(after).is_ok() {
            updated += 1;
        }
    }
    updated
}

/// Core AIMD / Economic Hill-Climbing state machine per `(provider, local_model)`.
fn recompute_profile_after_event(
    db: &Db,
    cfg: &EquinoxConfig,
    profile: &mut AdaptiveProfileRow,
    event: &AdaptiveTrajectoryRow,
    env: &BudgetEnvelopeStatus,
    was_update_only: bool,
    is_neutral_unverified: bool,
) {
    let mut hist = db
        .list_adaptive_trajectory_for_pair(&profile.provider, &profile.local_model, 40)
        .unwrap_or_default();
    normalize_trajectory_rows(db, cfg, &mut hist);
    profile.total_runs = hist.len() as i64;
    profile.total_net_roi_usd = round4(hist.iter().map(|h| h.net_roi_usd).sum());
    profile.updated_at = Utc::now().to_rfc3339();

    if was_update_only || is_neutral_unverified {
        return;
    }

    let pe = provider_economics(&profile.provider);
    let cap = cfg.resource_budget.max_level_cap.min(4);
    let win = event.first_pass_ok && !event.rework_detected && event.net_roi_usd > 0.0;

    if win {
        profile.consecutive_wins += 1;
        profile.consecutive_losses = 0;
    } else {
        profile.consecutive_losses += 1;
        profile.consecutive_wins = 0;
    }

    // Manual lock respects user override while still tracking stats
    if profile.manual_override_level.is_some() || !cfg.resource_budget.adaptive_enabled {
        return;
    }

    let now = Utc::now();
    let in_cooldown = profile
        .cooldown_until
        .as_deref()
        .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
        .map(|dt| dt.with_timezone(&Utc) > now)
        .unwrap_or(false);

    // 1. Check if this event was testing an active Probe level (current_level + 1)
    if let Some(pl) = profile.probe_level {
        if event.level >= pl {
            if win {
                profile.probe_wins += 1;
                if profile.probe_wins >= 2 {
                    profile.current_level = pl.min(cap);
                    profile.probe_level = None;
                    profile.probe_wins = 0;
                    profile.sweet_spot_level = Some(profile.current_level);
                    profile.last_transition_reason = format!(
                        "Promovido para L{}: 2 sondas seguidas em L{pl} com ROI líquido positivo (+US$ {:.3}).",
                        profile.current_level, event.net_roi_usd
                    );
                    return;
                } else {
                    profile.last_transition_reason = format!(
                        "Sonda L{pl}: 1/2 aprovada (+US$ {:.3} líquidos) — falta 1 validação para consolidar.",
                        event.net_roi_usd
                    );
                    return;
                }
            } else {
                // Probe failed or cost more to review than it saved -> Lock current_level as Sweet Spot!
                profile.probe_level = None;
                profile.probe_wins = 0;
                profile.sweet_spot_level = Some(profile.current_level);
                profile.cooldown_until = Some((now + ChronoDuration::seconds(PROBE_COOLDOWN_SECS)).to_rfc3339());
                profile.last_transition_reason = format!(
                    "Sonda L{pl} bateu no teto econômico (ROI US$ {:.3}{}) — ponto ótimo travado em L{}.",
                    event.net_roi_usd,
                    if event.rework_detected { ", retrabalho detectado" } else { "" },
                    profile.current_level
                );
                return;
            }
        }
    }

    // 2. Multiplicative Decrease (protect user & ROI immediately on 2 consecutive losses or negative rolling ROI)
    let recent_at_cur: Vec<&AdaptiveTrajectoryRow> = hist
        .iter()
        .filter(|h| h.level == profile.current_level)
        .take(4)
        .collect();
    let rolling_roi: f64 = if recent_at_cur.len() >= 3 {
        recent_at_cur.iter().map(|h| h.net_roi_usd).sum()
    } else {
        1.0
    };

    if profile.current_level > 0 && (profile.consecutive_losses >= 2 || rolling_roi < 0.0) {
        let prev = profile.current_level;
        profile.current_level = prev.saturating_sub(1);
        profile.probe_level = None;
        profile.probe_wins = 0;
        profile.consecutive_losses = 0;
        profile.sweet_spot_level = Some(profile.current_level);
        profile.cooldown_until = Some((now + ChronoDuration::seconds(PROBE_COOLDOWN_SECS)).to_rfc3339());
        profile.last_transition_reason = format!(
            "Recuou L{prev} → L{} (custo de revisão/falhas reduziu ROI líquido) — ponto ótimo ajustado.",
            profile.current_level
        );
        return;
    }

    // 3. Additive Increase (Open gradual +1 Probe when GPU has headroom + strong positive ROI)
    if profile.probe_level.is_none()
        && !in_cooldown
        && cfg.resource_budget.allow_probe_when_idle
        && env.within_budget
        && profile.current_level < cap
    {
        let needed_wins = if env.gpu_idle_opportunity_pct >= 55 {
            2
        } else {
            3
        };
        if profile.consecutive_wins >= needed_wins && recent_at_cur.len() >= needed_wins as usize {
            let win_rate = recent_at_cur.iter().filter(|h| h.first_pass_ok).count() as f64
                / recent_at_cur.len() as f64;
            let avg_roi = recent_at_cur.iter().map(|h| h.net_roi_usd).sum::<f64>()
                / recent_at_cur.len() as f64;
            if win_rate >= pe.min_win_rate && avg_roi > 0.0 {
                let next_lvl = (profile.current_level + 1).min(cap);
                profile.probe_level = Some(next_lvl);
                profile.probe_wins = 0;
                profile.last_transition_reason = format!(
                    "Sonda L{next_lvl} aberta: {:.0}% acerto em L{} (+US$ {:.3}/task) e {}% folga no PC.",
                    win_rate * 100.0,
                    profile.current_level,
                    avg_roi,
                    env.headroom_pct
                );
            }
        }
    }
}

/// Idempotently seeds `adaptive_trajectory` and `adaptive_profiles` from existing completed local
/// `work_orders` so users immediately get their real applied benchmark curve on Day 0!
pub fn ensure_bootstrapped(db: &Db, cfg: &EquinoxConfig) {
    let existing_count = db.list_adaptive_trajectory(1).map(|v| v.len()).unwrap_or(0);
    if existing_count > 0 {
        return;
    }
    let Ok(mut wos) = db.list_work_orders(120) else {
        return;
    };
    // Replay oldest -> newest so AIMD progression mirrors real chronological trajectory!
    wos.reverse();
    for wo in wos {
        if wo.assigned_engine == "local"
            && matches!(wo.status.as_str(), "succeeded" | "applied" | "failed")
        {
            record_work_order_outcome(db, cfg, &wo);
        }
    }
}

/// Computes the exact live allowed complexity level for a `(provider, active_local_model)` pair.
/// Used by `worker::assess_local_scope_for_provider`, `hooks::evaluate_pre_tool`, and `mcp::equinox_get_context`.
pub fn effective_allowance_for(db: &Db, cfg: &EquinoxConfig, provider_raw: &str) -> EffectiveAllowance {
    ensure_bootstrapped(db, cfg);
    let provider = normalize_provider(provider_raw);
    // P1 Fix: Always evaluate AIMD allowance against the model that actually executes coding Work
    // Orders (`coder_model` when configured, else `model`), eliminating dual-lane misattribution!
    let model = cfg.local_engine.coder_model_name();
    let model_key = if model.is_empty() { "local" } else { model };
    let env = sample_envelope(cfg, false);
    let profile = db
        .get_adaptive_profile(provider, model_key)
        .ok()
        .flatten()
        .unwrap_or_else(|| default_profile(provider, model_key));

    let cap = cfg.resource_budget.max_level_cap.min(4);
    let effective_level = if let Some(manual) = profile.manual_override_level {
        manual.min(4)
    } else if !cfg.resource_budget.adaptive_enabled {
        1
    } else if !env.within_budget {
        // Under resource pressure, never probe higher and cap conservatively at L1
        profile.current_level.min(1)
    } else if let Some(pl) = profile.probe_level {
        pl.min(cap)
    } else {
        profile.current_level.min(cap)
    };

    let mut hist = db
        .list_adaptive_trajectory_for_pair(provider, model_key, 25)
        .unwrap_or_default();
    normalize_trajectory_rows(db, cfg, &mut hist);
    let first_pass_rate_pct = if hist.is_empty() {
        100
    } else {
        let ok = hist.iter().filter(|h| h.first_pass_ok).count();
        (((ok as f64 / hist.len() as f64) * 100.0).round() as u8).min(100)
    };
    let avg_net_roi_usd = if hist.is_empty() {
        0.0
    } else {
        round4(hist.iter().map(|h| h.net_roi_usd).sum::<f64>() / hist.len() as f64)
    };

    EffectiveAllowance {
        provider: provider.to_string(),
        local_model: model_key.to_string(),
        current_level: profile.current_level,
        probe_level: profile.probe_level,
        manual_override_level: profile.manual_override_level,
        sweet_spot_level: profile.sweet_spot_level,
        effective_level,
        spec: level_spec(effective_level),
        within_budget: env.within_budget,
        headroom_pct: env.headroom_pct,
        gpu_idle_opportunity_pct: env.gpu_idle_opportunity_pct,
        blocking_reason_pt: env.blocking_reason_pt,
        avg_net_roi_usd,
        first_pass_rate_pct,
        total_runs: profile.total_runs,
    }
}

fn weekday_label_pt(wd: u8) -> &'static str {
    match wd % 7 {
        0 => "Seg",
        1 => "Ter",
        2 => "Qua",
        3 => "Qui",
        4 => "Sex",
        5 => "Sáb",
        _ => "Dom",
    }
}

fn provider_strength_pt(provider: &str) -> &'static str {
    match provider {
        "claude" => "Arquitetura, revisão fina e decisões críticas",
        "codex" => "Edições cirúrgicas, testes rápidos e refactors",
        _ => "Contexto gigante, planejamento multi-arquivo e UI",
    }
}

/// Computes the exact last-reset and next-reset UTC timestamps for a provider whose weekly
/// quota resets at 00:00 local time on `reset_weekday` (0=Mon .. 6=Sun).
pub fn weekly_reset_window(
    now_local: chrono::DateTime<Local>,
    reset_weekday: u8,
) -> (chrono::DateTime<Utc>, chrono::DateTime<Utc>, i64, u8) {
    let target = (reset_weekday % 7) as i64;
    let cur = now_local.weekday().num_days_from_monday() as i64;
    let days_since = (cur - target).rem_euclid(7);
    let reset_date = now_local.date_naive() - ChronoDuration::days(days_since);
    let last_naive = reset_date.and_time(NaiveTime::from_hms_opt(0, 0, 0).unwrap());
    let last_local = Local
        .from_local_datetime(&last_naive)
        .earliest()
        .unwrap_or(now_local - ChronoDuration::days(days_since));
    let next_local = last_local + ChronoDuration::days(7);
    let now_utc = now_local.with_timezone(&Utc);
    let last_utc = last_local.with_timezone(&Utc);
    let next_utc = next_local.with_timezone(&Utc);
    let hours_left = (next_utc - now_utc).num_hours().max(0);
    let elapsed_secs = (now_utc - last_utc).num_seconds().clamp(0, 7 * 86_400);
    let elapsed_pct = (((elapsed_secs as f64 / (7.0 * 86_400.0)) * 100.0).round() as u8).min(100);
    (last_utc, next_utc, hours_left, elapsed_pct)
}

fn format_countdown_pt(hours_left: i64) -> String {
    let days = hours_left / 24;
    let rem_h = hours_left % 24;
    if days > 0 {
        format!("{days}d {rem_h}h")
    } else if rem_h > 0 {
        format!("{rem_h}h")
    } else {
        "< 1h".to_string()
    }
}

/// Evaluates staggered weekly quotas across Claude, Codex, and Antigravity/Gemini from real
/// billable tokens since each provider's own weekly reset day.
#[cfg(test)]
pub fn compute_weekly_coordinator(db: &Db, cfg: &EquinoxConfig) -> WeeklyCoordinatorSummary {
    let start_epoch = EquinoxConfig::quota_cache_epoch();
    compute_weekly_coordinator_inner(db, cfg, !cfg!(test), start_epoch)
}

pub fn compute_weekly_coordinator_with_epoch(
    db: &Db,
    cfg: &EquinoxConfig,
    start_epoch: u64,
) -> WeeklyCoordinatorSummary {
    compute_weekly_coordinator_inner(db, cfg, !cfg!(test), start_epoch)
}

/// Fast non-blocking weekly coordinator for hooks / MCP Turn-1 directives (<1ms, zero 400MB disk scan):
/// reads warm RAM cache first, then tiny `~/.equinox/weekly_cache.json` written by `equinox serve`.
pub fn compute_weekly_coordinator_fast(db: &Db, cfg: &EquinoxConfig) -> WeeklyCoordinatorSummary {
    // M16-02: Only serve warm RAM cache when fresh (`!hit.stale`) so invalidated/expired entries are never returned indefinitely!
    if let Some(hit) = crate::warm_cache::get("weekly_coordinator") {
        if !hit.stale {
            if let Ok(parsed) = serde_json::from_value::<WeeklyCoordinatorSummary>(hit.value) {
                return parsed;
            }
        }
    }
    if !cfg!(test) {
        let cache_path = EquinoxConfig::home_dir().join("weekly_cache.json");
        // M15-02: Enforce freshness (<= 120s) on the fast disk cache so stale snapshots never outlive settings changes!
        let fresh = std::fs::metadata(&cache_path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|mt| mt.elapsed().ok())
            .map(|age| age.as_secs() <= 120)
            .unwrap_or(false);
        if fresh {
            if let Ok(raw) = std::fs::read_to_string(&cache_path) {
                if let Ok(parsed) = serde_json::from_str::<WeeklyCoordinatorSummary>(&raw) {
                    return parsed;
                }
            }
        }
    }
    let start_epoch = EquinoxConfig::quota_cache_epoch();
    compute_weekly_coordinator_inner(db, cfg, false, start_epoch)
}

fn compute_weekly_coordinator_inner(
    db: &Db,
    cfg: &EquinoxConfig,
    allow_disk_scan: bool,
    start_epoch: u64,
) -> WeeklyCoordinatorSummary {
    let now_local = Local::now();
    let now_utc = Utc::now();
    let facets = if allow_disk_scan {
        crate::insights::collect_session_facets(
            db,
            now_utc - ChronoDuration::days(8),
            now_utc - ChronoDuration::hours(5),
        )
    } else {
        Vec::new()
    };

    let wq = &cfg.weekly_quota;
    let econ = &cfg.economics;
    // Live native telemetry for Codex (<2ms tail read from ~/.codex/sessions/*.jsonl!)
    let codex_live = if allow_disk_scan {
        crate::portfolio::read_codex_live_rate_limits()
    } else {
        None
    };

    let defs = [
        (
            "claude",
            "Claude",
            wq.claude_reset_weekday % 7,
            wq.claude_weekly_cap.max(100_000),
            econ.claude_monthly_usd,
            wq.claude_tier.as_str(),
        ),
        (
            "codex",
            "Codex",
            wq.codex_reset_weekday % 7,
            wq.codex_weekly_cap.max(100_000),
            econ.codex_monthly_usd,
            wq.codex_tier.as_str(),
        ),
        (
            "gemini",
            "Antigravity / Gemini",
            wq.gemini_reset_weekday % 7,
            wq.gemini_weekly_cap.max(100_000),
            econ.gemini_monthly_usd,
            wq.gemini_tier.as_str(),
        ),
    ];

    let mut rows: Vec<ProviderWeeklyQuota> = defs
        .iter()
        .map(|(prov, label, reset_wd, cap, monthly_usd, tier_id_raw)| {
            let tier_spec = crate::portfolio::tier_by_id_or_price(prov, tier_id_raw, *monthly_usd);
            let reported = wq.reported.get(*prov);

            // H14-05 + M16-01: Unified priority across ALL providers using the shared freshness predicate
            // (protects BOTH `user_calibrated` AND `mcp_report` whenever newer than Codex telemetry!).
            let live_for_prov = if *prov == "codex" {
                codex_live.as_ref().filter(|live| {
                    let next_ok = chrono::DateTime::<Utc>::from_timestamp(live.resets_at_epoch, 0)
                        .map(|dt| dt > now_utc)
                        .unwrap_or(false);
                    if !next_ok || live.window_minutes < crate::portfolio::MIN_WEEKLY_WINDOW_MINUTES {
                        return false;
                    }
                    !crate::portfolio::reported_is_newer_than_codex_live(reported, live)
                })
            } else {
                None
            };

            let mut effective_wd = *reset_wd;
            let (last_utc, next_utc, hours_left, elapsed_pct, reset_exact_label_pt) =
                if let Some(live) = live_for_prov {
                    let next_raw = chrono::DateTime::<Utc>::from_timestamp(live.resets_at_epoch, 0)
                        .unwrap_or(now_utc + ChronoDuration::days(7));
                    let win_secs = (live.window_minutes.max(1440) * 60) as i64;
                    let (last_dt, next_dt) =
                        crate::portfolio::normalize_weekly_reset_anchor(next_raw, now_utc, win_secs);
                    let h_left = (next_dt - now_utc).num_hours().max(0);
                    let el_secs = (now_utc - last_dt).num_seconds().clamp(0, win_secs);
                    let el_pct = (((el_secs as f64 / win_secs as f64) * 100.0).round() as u8).min(100);
                    let next_loc = next_dt.with_timezone(&Local);
                    effective_wd = next_loc.weekday().num_days_from_monday() as u8;
                    let exact_lbl = format!(
                        "{} {}",
                        weekday_label_pt(effective_wd),
                        next_loc.format("%H:%M")
                    );
                    (last_dt, next_dt, h_left, el_pct, exact_lbl)
                } else if let Some(rep_anchor) = reported
                    .and_then(|r| r.reset_at_iso.as_deref())
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|dt| dt.with_timezone(&Utc))
                {
                    let (last_dt, rep_next) =
                        crate::portfolio::normalize_weekly_reset_anchor(rep_anchor, now_utc, 7 * 86_400);
                    let h_left = (rep_next - now_utc).num_hours().max(0);
                    let el_secs = (now_utc - last_dt).num_seconds().clamp(0, 7 * 86_400);
                    let el_pct = (((el_secs as f64 / (7.0 * 86_400.0)) * 100.0).round() as u8).min(100);
                    let next_loc = rep_next.with_timezone(&Local);
                    effective_wd = next_loc.weekday().num_days_from_monday() as u8;
                    let exact_lbl = format!(
                        "{} {}",
                        weekday_label_pt(effective_wd),
                        next_loc.format("%H:%M")
                    );
                    (last_dt, rep_next, h_left, el_pct, exact_lbl)
                } else {
                    let (l, n, h, e) = weekly_reset_window(now_local, *reset_wd);
                    (l, n, h, e, weekday_label_pt(*reset_wd).to_string())
                };

            // H14-06: Measure EXACT event-timestamp-filtered tokens & API-equivalent USD burned strictly inside [last_utc, now_utc]!
            let (tokens_used, api_usd_used) = if allow_disk_scan {
                crate::telemetry::compute_provider_window_api_usd(prov, last_utc)
            } else {
                let mut t_sum = 0u64;
                let mut u_sum = 0.0f64;
                for f in &facets {
                    if normalize_provider(&f.provider) != *prov {
                        continue;
                    }
                    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&f.last_active_at) {
                        if dt.with_timezone(&Utc) >= last_utc {
                            t_sum = t_sum.saturating_add(f.billable_tokens);
                            let (i, cr, o, _) = crate::economics::facet_cost_breakdown(f);
                            u_sum += i + cr + o;
                        }
                    }
                }
                (t_sum, (u_sum * 100.0).round() / 100.0)
            };

            let mut weekly_api_cap_usd = tier_spec.weekly_api_capacity_usd.max(5.0);
            // Carry over empirical weekly API-$ budget across week rollovers once calibrated!
            if let Some(cal) = reported.and_then(|r| r.calibrated_weekly_api_usd) {
                if cal >= 5.0 {
                    weekly_api_cap_usd = cal;
                }
            }
            let (used_pct, data_source, data_source_label_pt, reported_at) =
                if let Some(live) = live_for_prov {
                    if live.used_percent >= 3.0 && api_usd_used >= 2.0 {
                        weekly_api_cap_usd = ((api_usd_used / (live.used_percent as f64 / 100.0)) * 100.0).round() / 100.0;
                    }
                    (
                        live.used_percent.round().clamp(0.0, 100.0) as u8,
                        "live_telemetry",
                        "Telemetria real",
                        Some(live.observed_at_iso.clone()),
                    )
                } else if let Some(rep) = reported.filter(|r| {
                    chrono::DateTime::parse_from_rfc3339(&r.reported_at)
                        .map(|dt| dt.with_timezone(&Utc) >= last_utc)
                        .unwrap_or(false)
                }) {
                    if let Some(cal) = rep.calibrated_weekly_api_usd {
                        if cal >= 5.0 {
                            weekly_api_cap_usd = cal;
                        }
                    }
                    // Smooth forward interpolation from reported % using real API-$ delta since report!
                    let delta_usd = (api_usd_used - rep.api_usd_at_report).max(0.0);
                    let delta_pct = (delta_usd / weekly_api_cap_usd) * 100.0;
                    let interp = (rep.used_pct as f64 + delta_pct).round().clamp(0.0, 100.0) as u8;
                    let (src, lbl) = if rep.source == "user_calibrated" {
                        ("user_calibrated", "Calibrado")
                    } else if rep.source == "codex_telemetry" {
                        ("live_telemetry", "Telemetria real")
                    } else {
                        ("mcp_report", "Via MCP")
                    };
                    (interp, src, lbl, Some(rep.reported_at.clone()))
                } else {
                    // Honest API-$ estimate (never screams fake 100% on cheap cache tokens!)
                    let est = ((api_usd_used / weekly_api_cap_usd) * 100.0).round().clamp(0.0, 94.0) as u8;
                    (est, "estimated_api", "Estimado (API $)", None)
                };

            let pacing_delta = used_pct as i16 - elapsed_pct as i16;

            // Uncalibrated API-$ estimates NEVER trigger urgent critical/hot alarms!
            let (status, status_label_pt) = if data_source == "estimated_api" {
                if used_pct >= 74 {
                    ("uncalibrated", "Estimado · sincronize")
                } else if used_pct <= 25 {
                    ("surplus", "Com folga")
                } else {
                    ("on_pace", "No ritmo")
                }
            } else if used_pct >= 88 {
                ("critical", "Cota crítica")
            } else if used_pct >= 74 || (pacing_delta >= 24 && hours_left >= 36) {
                ("hot", "Poupe cota")
            } else if hours_left <= 38 && used_pct <= 72 {
                ("use_or_lose", "Use ou perca")
            } else if pacing_delta <= -18 || used_pct <= 25 {
                ("surplus", "Com folga")
            } else {
                ("on_pace", "No ritmo")
            };

            ProviderWeeklyQuota {
                provider: (*prov).to_string(),
                label: (*label).to_string(),
                monthly_plan_usd: *monthly_usd,
                reset_weekday: effective_wd,
                reset_day_label_pt: weekday_label_pt(effective_wd).to_string(),
                last_reset_at: last_utc.to_rfc3339(),
                next_reset_at: next_utc.to_rfc3339(),
                hours_until_reset: hours_left,
                reset_countdown_pt: format_countdown_pt(hours_left),
                week_elapsed_pct: elapsed_pct,
                weekly_tokens_used: tokens_used,
                weekly_cap_tokens: *cap,
                weekly_used_pct: used_pct,
                pacing_delta_pct: pacing_delta,
                status: status.to_string(),
                status_label_pt: status_label_pt.to_string(),
                recommended_action_pt: String::new(),
                recommended_peer_fallback: None,
                strength_hint_pt: provider_strength_pt(prov).to_string(),
                tier_id: tier_spec.id,
                tier_name: tier_spec.name,
                data_source: data_source.to_string(),
                data_source_label_pt: data_source_label_pt.to_string(),
                weekly_api_usd_used: api_usd_used,
                weekly_api_cap_usd: (weekly_api_cap_usd * 100.0).round() / 100.0,
                reset_exact_label_pt,
                reported_at,
            }
        })
        .collect();

    // Rank best provider to prioritize RIGHT NOW:
    // Highest urgency = "use_or_lose" (expiring soon with lots left), then biggest unused surplus
    let priority_idx = rows
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| {
            let score = |r: &ProviderWeeklyQuota| -> i64 {
                let free_pct = 100i64 - r.weekly_used_pct as i64;
                let measured_bonus = if r.data_source != "estimated_api" { 35 } else { 0 };
                let urgency_bonus = if r.status == "use_or_lose" {
                    200 + (48 - r.hours_until_reset.min(48)) * 3
                } else if r.status == "surplus" {
                    80
                } else if r.status == "critical" {
                    -200
                } else if r.status == "hot" {
                    -100
                } else if r.status == "uncalibrated" {
                    -40
                } else {
                    0
                };
                free_pct + urgency_bonus + measured_bonus
            };
            score(a).cmp(&score(b))
        })
        .map(|(i, _)| i)
        .unwrap_or(0);

    let priority_provider = rows[priority_idx].provider.clone();
    let priority_label = rows[priority_idx].label.clone();

    let mut conserve_providers = Vec::new();
    for i in 0..rows.len() {
        let is_hot = matches!(rows[i].status.as_str(), "hot" | "critical");
        if is_hot {
            conserve_providers.push(rows[i].provider.clone());
        }
        // Best fallback peer for this provider (different provider with lowest used_pct / use_or_lose)
        let best_peer = rows
            .iter()
            .filter(|other| other.provider != rows[i].provider && other.status != "critical")
            .max_by_key(|other| {
                let free = 100i64 - other.weekly_used_pct as i64;
                let bonus = if other.status == "use_or_lose" { 120 } else { 0 };
                free + bonus
            })
            .map(|o| (o.provider.clone(), o.label.clone(), 100u8.saturating_sub(o.weekly_used_pct)));

        rows[i].recommended_peer_fallback = best_peer.as_ref().map(|(p, _, _)| p.clone());
        rows[i].recommended_action_pt = match rows[i].status.as_str() {
            "critical" => {
                if let Some((ref pid, ref plbl, pfree)) = best_peer {
                    format!(
                        "Limite semanal próximo ({}%) faltando {} p/ reset — delegue à GPU local ou passe bastão para {} (`target_engine=\"{pid}\"`, {pfree}% livre).",
                        rows[i].weekly_used_pct, rows[i].reset_countdown_pt, plbl
                    )
                } else {
                    format!(
                        "Limite semanal em {}% (reset em {}) — maximize offload na GPU local até virar a semana.",
                        rows[i].weekly_used_pct, rows[i].reset_countdown_pt
                    )
                }
            }
            "hot" => {
                if let Some((ref pid, ref plbl, pfree)) = best_peer {
                    let delta = rows[i].pacing_delta_pct;
                    let delta_str = if delta >= 0 {
                        format!("+{delta} pts acima")
                    } else {
                        format!("{} pts abaixo", delta.abs())
                    };
                    format!(
                        "Ritmo em {delta_str} do esperado na semana — suba offload local e desvie tarefas pesadas para {} (`target_engine=\"{pid}\"`, {pfree}% livre).",
                        plbl
                    )
                } else {
                    format!(
                        "Ritmo acelerado ({}% usado com {} até reset) — delegue micro e médias fatias para a GPU local.",
                        rows[i].weekly_used_pct, rows[i].reset_countdown_pt
                    )
                }
            }
            "use_or_lose" => {
                let free = 100u8.saturating_sub(rows[i].weekly_used_pct);
                format!(
                    "Reseta em {} ({}) com {free}% da cota semanal livre — PRIORIZE agora para não desperdiçar cota paga!",
                    rows[i].reset_countdown_pt, rows[i].reset_day_label_pt
                )
            }
            "uncalibrated" => format!(
                "Estimativa local ({}% estimado · reset {}) — clique em Sincronizar para informar a % real do seu painel e calibrar este plano.",
                rows[i].weekly_used_pct, rows[i].reset_day_label_pt
            ),
            "surplus" => {
                let free = 100u8.saturating_sub(rows[i].weekly_used_pct);
                format!(
                    "{free}% de folga na semana (reset {}) — ótimo destino para receber tarefas de outros provedores quentes.",
                    rows[i].reset_day_label_pt
                )
            }
            _ => format!(
                "Consumo alinhado ao calendário ({}% usado · {}% da semana · reset {}).",
                rows[i].weekly_used_pct, rows[i].week_elapsed_pct, rows[i].reset_day_label_pt
            ),
        };
    }

    let mut distinct_days = rows.iter().map(|r| r.reset_weekday).collect::<Vec<_>>();
    distinct_days.sort_unstable();
    distinct_days.dedup();
    let distinct_reset_days = distinct_days.len();
    let total_monthly_usd: f64 = rows.iter().map(|r| r.monthly_plan_usd).sum();

    let prio = &rows[priority_idx];
    let prio_free = 100u8.saturating_sub(prio.weekly_used_pct);
    let coordinator_headline_pt = if !conserve_providers.is_empty() {
        let hot_names = rows
            .iter()
            .filter(|r| matches!(r.status.as_str(), "hot" | "critical"))
            .map(|r| format!("{} ({}%)", r.label, r.weekly_used_pct))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "Priorize {} ({prio_free}% livre, reset em {}) · Poupe {hot_names} com GPU local + passagem de bastão.",
            prio.label, prio.reset_countdown_pt
        )
    } else if prio.status == "use_or_lose" {
        format!(
            "Janela Use-ou-Perca: {} reseta em {} ({}) com {prio_free}% livre — concentre o trabalho pesado nele antes de virar!",
            prio.label, prio.reset_countdown_pt, prio.reset_day_label_pt
        )
    } else {
        format!(
            "Semana equilibrada nos 3 provedores ({distinct_reset_days} dias de reset escalonados) · Maior folga agora: {} ({prio_free}% livre).",
            prio.label
        )
    };

    let trio_economics_note_pt = if wq.plan_bundle == "trio_20" || total_monthly_usd <= 80.0 {
        format!(
            "Estratégia Trio Smart (US$ {:.0}/mês vs US$ 100+ em 1 provedor): 3 cotas semanais com resets escalonados ({} dias diferentes) + GPU local eliminam dias travados e aproveitam o ponto forte de cada IA.",
            total_monthly_usd, distinct_reset_days
        )
    } else {
        format!(
            "Trio Ultra (US$ {:.0}/mês · {} dias de reset escalonados): coordenando o relay semanal entre {}, {} e {} + GPU local, você evita bater no teto de um provedor enquanto outro expira com cota sobrando.",
            total_monthly_usd,
            distinct_reset_days,
            rows[0].reset_day_label_pt,
            rows[1].reset_day_label_pt,
            rows[2].reset_day_label_pt,
        )
    };

    let summary = WeeklyCoordinatorSummary {
        plan_bundle: wq.plan_bundle.clone(),
        total_monthly_usd,
        providers: rows,
        priority_provider,
        priority_label,
        conserve_providers,
        distinct_reset_days,
        coordinator_headline_pt,
        trio_economics_note_pt,
    };
    // M16-02 + M17-01: Serialize RAM + atomic disk cache publication with invalidation under the
    // shared quota-cache epoch mutex so an in-flight scan can NEVER overwrite a newer invalidation!
    if allow_disk_scan {
        let summary_val = serde_json::to_value(&summary).ok();
        let summary_json = serde_json::to_string(&summary).ok();
        EquinoxConfig::publish_if_quota_epoch(start_epoch, || {
            if let Some(v) = summary_val {
                crate::warm_cache::put("weekly_coordinator", v, 35);
            }
            if let Some(json_txt) = summary_json {
                let _ = crate::config::atomic_write_file(
                    &EquinoxConfig::home_dir().join("weekly_cache.json"),
                    json_txt.as_bytes(),
                );
            }
        });
    }
    summary
}

pub fn update_weekly_quota_config(
    cfg: &mut EquinoxConfig,
    req: UpdateWeeklyQuotaReq,
) -> Result<WeeklyQuotaConfig, String> {
    let apply = |base: &EquinoxConfig| -> EquinoxConfig {
        let mut candidate = base.clone();
        if let Some(ref bundle) = req.plan_bundle {
            candidate
                .weekly_quota
                .apply_bundle(bundle, &mut candidate.economics);
        }
        let mut custom_caps = false;
        if let Some(ref t) = req.claude_tier {
            candidate
                .weekly_quota
                .apply_provider_tier("claude", t, &mut candidate.economics);
            custom_caps = true;
        }
        if let Some(ref t) = req.codex_tier {
            candidate
                .weekly_quota
                .apply_provider_tier("codex", t, &mut candidate.economics);
            custom_caps = true;
        }
        if let Some(ref t) = req.gemini_tier {
            candidate
                .weekly_quota
                .apply_provider_tier("gemini", t, &mut candidate.economics);
            custom_caps = true;
        }
        // M15-02 + H17-04: Changing reset weekday clears stale exact `reset_at_iso` and bumps provider revision!
        if let Some(d) = req.claude_reset_weekday {
            let wd = d % 7;
            if wd != candidate.weekly_quota.claude_reset_weekday {
                candidate.weekly_quota.clear_reported_reset("claude");
            }
            candidate.weekly_quota.claude_reset_weekday = wd;
        }
        if let Some(d) = req.codex_reset_weekday {
            let wd = d % 7;
            if wd != candidate.weekly_quota.codex_reset_weekday {
                candidate.weekly_quota.clear_reported_reset("codex");
            }
            candidate.weekly_quota.codex_reset_weekday = wd;
        }
        if let Some(d) = req.gemini_reset_weekday {
            let wd = d % 7;
            if wd != candidate.weekly_quota.gemini_reset_weekday {
                candidate.weekly_quota.clear_reported_reset("gemini");
            }
            candidate.weekly_quota.gemini_reset_weekday = wd;
        }
        if let Some(c) = req.claude_weekly_cap {
            let next_c = c.clamp(100_000, 200_000_000);
            if next_c != candidate.weekly_quota.claude_weekly_cap {
                candidate.weekly_quota.claude_weekly_cap = next_c;
                candidate.weekly_quota.bump_provider_revision("claude");
            }
            custom_caps = true;
        }
        if let Some(c) = req.codex_weekly_cap {
            let next_c = c.clamp(100_000, 200_000_000);
            if next_c != candidate.weekly_quota.codex_weekly_cap {
                candidate.weekly_quota.codex_weekly_cap = next_c;
                candidate.weekly_quota.bump_provider_revision("codex");
            }
            custom_caps = true;
        }
        if let Some(c) = req.gemini_weekly_cap {
            let next_c = c.clamp(100_000, 200_000_000);
            if next_c != candidate.weekly_quota.gemini_weekly_cap {
                candidate.weekly_quota.gemini_weekly_cap = next_c;
                candidate.weekly_quota.bump_provider_revision("gemini");
            }
            custom_caps = true;
        }
        // M15-02 + M16-02 + H17-04 + C17-CL-L03: Price-only edits compared via `config::usd_cents`
        // invalidate stale calibration AND bump the provider revision!
        if let Some(m) = req.claude_monthly_usd {
            let next = m.max(0.0);
            if crate::config::usd_cents(next)
                != crate::config::usd_cents(candidate.economics.claude_monthly_usd)
            {
                candidate.weekly_quota.clear_reported_calibration("claude");
            }
            candidate.economics.claude_monthly_usd = next;
            custom_caps = true;
        }
        if let Some(m) = req.codex_monthly_usd {
            let next = m.max(0.0);
            if crate::config::usd_cents(next)
                != crate::config::usd_cents(candidate.economics.codex_monthly_usd)
            {
                candidate.weekly_quota.clear_reported_calibration("codex");
            }
            candidate.economics.codex_monthly_usd = next;
            custom_caps = true;
        }
        if let Some(m) = req.gemini_monthly_usd {
            let next = m.max(0.0);
            if crate::config::usd_cents(next)
                != crate::config::usd_cents(candidate.economics.gemini_monthly_usd)
            {
                candidate.weekly_quota.clear_reported_calibration("gemini");
            }
            candidate.economics.gemini_monthly_usd = next;
            custom_caps = true;
        }
        if custom_caps && req.plan_bundle.is_none() {
            candidate.weekly_quota.plan_bundle = "custom".to_string();
        }
        candidate
    };

    cfg.mutate_locked(|c| {
        let updated = apply(c);
        *c = updated;
        Ok(c.weekly_quota.clone())
    })
    .map(|wq| {
        EquinoxConfig::invalidate_quota_caches();
        wq
    })
    .map_err(|e| format!("Failed saving config: {e}"))
}

/// Builds a razor-short 2-line provider-specific adaptive directive injected into
/// `equinox_get_context` and provider hooks (`SessionStart` / `UserPromptSubmit`).
pub fn build_provider_directive(db: &Db, cfg: &EquinoxConfig, provider_raw: &str) -> String {
    let a = effective_allowance_for(db, cfg, provider_raw);
    let pe = provider_economics(&a.provider);
    let verify_note = if a.spec.verify_required {
        ", `verify_cmd` obrigatório"
    } else {
        ""
    };
    let probe_hint = if let Some(pl) = a.probe_level {
        if a.within_budget && a.manual_override_level.is_none() {
            format!(
                " | SONDA L{pl} ATIVA: PC com {}% folga e GPU ociosa ({}%) — pode testar 1 tarefa de complexidade L{pl} ({}) para calibrar seu ponto ótimo!",
                a.headroom_pct, a.gpu_idle_opportunity_pct, level_spec(pl).examples_pt
            )
        } else {
            String::new()
        }
    } else if let Some(ref reason) = a.blocking_reason_pt {
        format!(" | Envelope de recursos: {reason} (mantendo fatias seguras).")
    } else if let Some(ss) = a.sweet_spot_level {
        format!(" | Ponto ótimo calibrado: L{ss} ({}% 1ª passagem, ROI médio US$ {:.3}/task).", a.first_pass_rate_pct, a.avg_net_roi_usd)
    } else {
        format!(" | Calibrando ({} tarefas, {}% 1ª passagem, GPU {}% ociosa).", a.total_runs, a.first_pass_rate_pct, a.gpu_idle_opportunity_pct)
    };

    // Weekly staggered quota relay coaching (<1ms, zero cold disk scan in hooks/MCP!)
    let wq = compute_weekly_coordinator_fast(db, cfg);
    let weekly_hint = wq
        .providers
        .iter()
        .find(|p| p.provider == a.provider)
        .map(|me| {
            if matches!(me.status.as_str(), "hot" | "critical") {
                if let Some(ref peer) = me.recommended_peer_fallback {
                    format!(
                        "\n- **Relay Semanal:** sua cota semanal está em {}% (reset em {}) — priorize offload na GPU local ou delegue via `target_engine=\"{peer}\"`!",
                        me.weekly_used_pct, me.reset_countdown_pt
                    )
                } else {
                    format!(
                        "\n- **Relay Semanal:** sua cota semanal está em {}% (reset em {}) — priorize offload na GPU local!",
                        me.weekly_used_pct, me.reset_countdown_pt
                    )
                }
            } else if let Some(uol) = wq
                .providers
                .iter()
                .find(|p| p.provider != a.provider && p.status == "use_or_lose")
            {
                let free = 100u8.saturating_sub(uol.weekly_used_pct);
                format!(
                    "\n- **Relay Semanal:** {} reseta em {} com {free}% livre (use ou perca) — ótimo momento para delegar tarefas pesadas via `target_engine=\"{}\"`.",
                    uol.label, uol.reset_countdown_pt, uol.provider
                )
            } else {
                String::new()
            }
        })
        .unwrap_or_default();

    format!(
        "Perfil Adaptativo [{} × {}]: **{} ({})** — até {} arq, <={} linhas, spec <={} chars{verify_note} ({}).{probe_hint}{weekly_hint}",
        pe.label,
        a.local_model,
        a.spec.code,
        a.spec.name_pt,
        a.spec.max_files,
        a.spec.max_file_lines,
        a.spec.max_spec_chars,
        a.spec.examples_pt
    )
}

/// Updates user's Resource Budget Envelope config safely via centralized interprocess transaction (H18-03).
pub fn update_budget_config(
    cfg: &mut EquinoxConfig,
    req: UpdateBudgetReq,
) -> Result<ResourceBudgetConfig, String> {
    let updated = cfg
        .mutate_locked(|c| {
            if let Some(ref p) = req.preset {
                c.resource_budget.apply_preset(p);
            }
            let mut customized = false;
            if let Some(en) = req.adaptive_enabled {
                c.resource_budget.adaptive_enabled = en;
            }
            if let Some(ram) = req.min_free_ram_gb {
                c.resource_budget.min_free_ram_gb = ram.clamp(1.5, 24.0);
                customized = true;
            }
            if let Some(vram) = req.max_vram_pct {
                c.resource_budget.max_vram_pct = vram.clamp(35, 96);
                customized = true;
            }
            if let Some(cpu) = req.max_cpu_pct {
                c.resource_budget.max_cpu_pct = cpu.clamp(30, 95);
                customized = true;
            }
            if let Some(gpu) = req.max_gpu_util_pct {
                c.resource_budget.max_gpu_util_pct = gpu.clamp(25, 95);
                customized = true;
            }
            if let Some(cap) = req.max_level_cap {
                c.resource_budget.max_level_cap = cap.min(4);
                customized = true;
            }
            if let Some(probe) = req.allow_probe_when_idle {
                c.resource_budget.allow_probe_when_idle = probe;
            }
            if customized && req.preset.is_none() {
                c.resource_budget.preset = "custom".to_string();
            }
            Ok(c.resource_budget.clone())
        })
        .map_err(|e| format!("Failed saving budget config: {e}"))?;
    crate::warm_cache::evict_prefix("adaptive");
    Ok(updated)
}

/// Manual user action on a `(provider, local_model)` adaptive profile:
/// `"set_level"` | `"probe_next"` | `"reset_auto"`.
pub fn update_profile_action(
    db: &Db,
    cfg: &EquinoxConfig,
    req: UpdateProfileReq,
) -> anyhow::Result<AdaptiveProfileRow> {
    let provider = normalize_provider(&req.provider);
    let model = req
        .local_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| cfg.local_engine.coder_model_name());
    let model = if model.is_empty() { "local" } else { model };

    let mut row = db
        .get_adaptive_profile(provider, model)?
        .unwrap_or_else(|| default_profile(provider, model));
    row.updated_at = Utc::now().to_rfc3339();

    match req.action.trim().to_ascii_lowercase().as_str() {
        "set_level" => {
            let lvl = req.level.unwrap_or(1).min(4);
            row.manual_override_level = Some(lvl);
            row.current_level = lvl;
            row.probe_level = None;
            row.cooldown_until = None;
            row.last_transition_reason =
                format!("Nível travado manualmente em L{lvl} pelo usuário.");
        }
        "probe_next" => {
            let cap = cfg.resource_budget.max_level_cap.min(4);
            let next = (row.current_level + 1).min(cap);
            row.manual_override_level = None;
            row.probe_level = Some(next);
            row.probe_wins = 0;
            row.cooldown_until = None;
            row.last_transition_reason = format!(
                "Sonda manual em L{next} iniciada — próxima tarefa do {} pode testar esse degrau.",
                provider_economics(provider).label
            );
        }
        _ => {
            row.manual_override_level = None;
            row.cooldown_until = None;
            row.last_transition_reason =
                "Modo automático reativado — Equinox calibra a fronteira conforme o ROI real."
                    .to_string();
        }
    }

    db.upsert_adaptive_profile(&row)?;
    crate::warm_cache::evict_prefix("adaptive");
    Ok(row)
}

/// Real-world per-model Net ROI summary consumed by `profile_advisor.rs` to blend actual
/// daily profitability into local model recommendations!
pub fn collect_model_real_world_roi(db: &Db) -> HashMap<String, ModelRealWorldRoi> {
    let Ok(rows) = db.list_adaptive_trajectory(300) else {
        return HashMap::new();
    };
    let mut grouped: HashMap<String, Vec<AdaptiveTrajectoryRow>> = HashMap::new();
    for r in rows {
        let key = r.local_model.trim().to_ascii_lowercase();
        if !key.is_empty() {
            grouped.entry(key).or_default().push(r);
        }
    }
    let mut out = HashMap::new();
    for (k, list) in grouped {
        let n = list.len();
        if n == 0 {
            continue;
        }
        let ok = list.iter().filter(|r| r.first_pass_ok).count();
        let rw = list.iter().filter(|r| r.rework_detected).count();
        let total_net: f64 = list.iter().map(|r| r.net_roi_usd).sum();
        let highest_prof = list
            .iter()
            .filter(|r| r.net_roi_usd > 0.0 && r.first_pass_ok)
            .map(|r| r.level)
            .max()
            .unwrap_or(0);
        out.insert(
            k,
            ModelRealWorldRoi {
                model: list[0].local_model.clone(),
                total_runs: n,
                first_pass_pct: (((ok as f64 / n as f64) * 100.0).round() as u8).min(100),
                rework_pct: (((rw as f64 / n as f64) * 100.0).round() as u8).min(100),
                avg_net_roi_usd: round4(total_net / n as f64),
                total_net_roi_usd: round4(total_net),
                highest_profitable_level: highest_prof,
            },
        );
    }
    out
}

/// Builds the full `/api/adaptive` dashboard payload (envelope + per-provider profiles +
/// applied Complexity × Net ROI frontier curve + trajectory log + Portuguese insights).
#[cfg(test)]
pub fn build_adaptive_dashboard(db: &Db, cfg: &EquinoxConfig) -> AdaptiveDashboard {
    let start_epoch = EquinoxConfig::quota_cache_epoch();
    build_adaptive_dashboard_with_epoch(db, cfg, start_epoch)
}

/// M17-01: Builds the dashboard using an epoch captured atomically alongside the config snapshot.
pub fn build_adaptive_dashboard_with_epoch(
    db: &Db,
    cfg: &EquinoxConfig,
    start_epoch: u64,
) -> AdaptiveDashboard {
    ensure_bootstrapped(db, cfg);
    let envelope = sample_envelope(cfg, true);
    let coder_name = cfg.local_engine.coder_model_name();
    let active_model = if coder_name.is_empty() {
        "local".to_string()
    } else {
        coder_name.to_string()
    };

    let mut all_traj = db.list_all_adaptive_trajectory().unwrap_or_default();
    normalize_trajectory_rows(db, cfg, &mut all_traj);
    let stored_profiles = db.list_adaptive_profiles().unwrap_or_default();

    // Ensure the 3 core frontier providers always have a visible card on the active local model
    let mut pair_map: HashMap<(String, String), AdaptiveProfileRow> = HashMap::new();
    for p in ["claude", "codex", "gemini"] {
        pair_map.insert(
            (p.to_string(), active_model.clone()),
            default_profile(p, &active_model),
        );
    }
    for sp in stored_profiles {
        pair_map.insert((sp.provider.clone(), sp.local_model.clone()), sp);
    }

    let mut profiles: Vec<AdaptiveProfileView> = pair_map
        .into_values()
        .map(|row| {
            let pe = provider_economics(&row.provider);
            let is_active_model = row.local_model.eq_ignore_ascii_case(&active_model);
            let hist: Vec<&AdaptiveTrajectoryRow> = all_traj
                .iter()
                .filter(|t| t.provider == row.provider && t.local_model == row.local_model)
                .collect();
            let n = hist.len();
            let measured: Vec<&AdaptiveTrajectoryRow> = hist
                .iter()
                .copied()
                .filter(|h| !is_neutral_unverified_row(h))
                .collect();
            let measured_n = measured.len();
            let first_pass_rate_pct = if measured_n == 0 {
                100
            } else {
                (((measured.iter().filter(|h| h.first_pass_ok).count() as f64 / measured_n as f64)
                    * 100.0)
                    .round() as u8)
                    .min(100)
            };
            let rework_rate_pct = if measured_n == 0 {
                0
            } else {
                (((measured.iter().filter(|h| h.rework_detected).count() as f64
                    / measured_n as f64)
                    * 100.0)
                    .round() as u8)
                    .min(100)
            };
            let avg_quality_score = if n == 0 {
                0
            } else {
                ((hist.iter().map(|h| h.quality_score as f64).sum::<f64>() / n as f64).round()
                    as u8)
                    .min(100)
            };
            let gross_saved_usd = round4(hist.iter().map(|h| h.gross_saved_usd).sum());
            let review_and_rework_usd = round4(
                hist.iter()
                    .map(|h| h.spec_review_cost_usd + h.rework_cost_usd)
                    .sum(),
            );
            let total_net_roi_usd = round4(hist.iter().map(|h| h.net_roi_usd).sum());
            let avg_net_roi_usd = if measured_n == 0 {
                0.0
            } else {
                round4(total_net_roi_usd / measured_n as f64)
            };

            let cap = cfg.resource_budget.max_level_cap.min(4);
            let effective_level = if let Some(m) = row.manual_override_level {
                m.min(4)
            } else if !cfg.resource_budget.adaptive_enabled {
                1
            } else if !envelope.within_budget {
                row.current_level.min(1)
            } else if let Some(pl) = row.probe_level {
                pl.min(cap)
            } else {
                row.current_level.min(cap)
            };

            let status_badge = if row.manual_override_level.is_some() {
                format!("Manual · L{effective_level}")
            } else if !cfg.resource_budget.adaptive_enabled {
                "Estático · L1".into()
            } else if !envelope.within_budget {
                "Envelope pausou".into()
            } else if let Some(pl) = row.probe_level {
                format!("Sondando L{pl}")
            } else if let Some(ss) = row.sweet_spot_level {
                format!("Ponto ótimo · L{ss}")
            } else if n == 0 {
                "Pronto p/ calibrar".into()
            } else {
                format!("Calibrando · L{}", row.current_level)
            };

            let directive_preview = if is_active_model {
                build_provider_directive(db, cfg, &row.provider)
            } else {
                format!(
                    "Histórico em {} · L{} ({n} tarefas, ROI líquido US$ {:.3}).",
                    row.local_model, row.current_level, total_net_roi_usd
                )
            };

            AdaptiveProfileView {
                provider: row.provider,
                provider_label: pe.label.to_string(),
                local_model: row.local_model,
                is_active_model,
                current_level: row.current_level,
                effective_level,
                sweet_spot_level: row.sweet_spot_level,
                probe_level: row.probe_level,
                manual_override_level: row.manual_override_level,
                level_spec: level_spec(effective_level),
                consecutive_wins: row.consecutive_wins,
                consecutive_losses: row.consecutive_losses,
                probe_wins: row.probe_wins,
                total_runs: n as i64,
                first_pass_rate_pct,
                rework_rate_pct,
                avg_quality_score,
                gross_saved_usd,
                review_and_rework_usd,
                total_net_roi_usd,
                avg_net_roi_usd,
                status_badge,
                last_transition_reason: row.last_transition_reason,
                directive_preview,
                cooldown_until: row.cooldown_until,
                updated_at: row.updated_at,
            }
        })
        .collect();

    // Active model cards first (Claude, Codex, Antigravity), then historical models sorted by runs
    profiles.sort_by(|a, b| {
        b.is_active_model
            .cmp(&a.is_active_model)
            .then_with(|| {
                if a.is_active_model && b.is_active_model {
                    provider_sort_rank(&a.provider).cmp(&provider_sort_rank(&b.provider))
                } else {
                    b.total_runs.cmp(&a.total_runs)
                }
            })
    });

    // Build real-world Complexity Frontier Curve: (provider, local_model, level)
    let mut buckets: HashMap<(String, String, u8), Vec<&AdaptiveTrajectoryRow>> = HashMap::new();
    for t in &all_traj {
        buckets
            .entry((t.provider.clone(), t.local_model.clone(), t.level))
            .or_default()
            .push(t);
    }

    // Determine best positive-ROI level per (provider, local_model) using measured rows only
    let mut best_lvl_by_pair: HashMap<(String, String), (u8, f64)> = HashMap::new();
    for ((prov, mdl, lvl), items) in &buckets {
        let measured: Vec<&&AdaptiveTrajectoryRow> = items
            .iter()
            .filter(|x| !is_neutral_unverified_row(x))
            .collect();
        if measured.is_empty() {
            continue;
        }
        let avg_net =
            measured.iter().map(|x| x.net_roi_usd).sum::<f64>() / measured.len() as f64;
        if avg_net > 0.0 {
            let entry = best_lvl_by_pair
                .entry((prov.clone(), mdl.clone()))
                .or_insert((*lvl, avg_net));
            if avg_net > entry.1 {
                *entry = (*lvl, avg_net);
            }
        }
    }

    let mut curve: Vec<FrontierCurvePoint> = buckets
        .into_iter()
        .map(|((prov, mdl, lvl), items)| {
            let n = items.len();
            let measured: Vec<&AdaptiveTrajectoryRow> = items
                .iter()
                .copied()
                .filter(|x| !is_neutral_unverified_row(x))
                .collect();
            let verified_runs = measured.len();
            let unverified_runs = n.saturating_sub(verified_runs);
            let avg_dur =
                (items.iter().map(|x| x.duration_ms as f64).sum::<f64>() / n as f64) / 1000.0;
            let avg_q =
                (items.iter().map(|x| x.quality_score as f64).sum::<f64>() / n as f64).round() as u8;
            let total_net = round4(measured.iter().map(|x| x.net_roi_usd).sum());
            let (first_pass_pct, rework_pct, avg_gross, avg_review, avg_net, verdict) =
                if verified_runs == 0 {
                    (0u8, 0u8, 0.0, 0.0, 0.0, "calibrando".to_string())
                } else {
                    let ok = measured.iter().filter(|x| x.first_pass_ok).count();
                    let rw = measured.iter().filter(|x| x.rework_detected).count();
                    let avg_gross = round4(
                        measured.iter().map(|x| x.gross_saved_usd).sum::<f64>()
                            / verified_runs as f64,
                    );
                    let avg_review = round4(
                        measured
                            .iter()
                            .map(|x| x.spec_review_cost_usd + x.rework_cost_usd)
                            .sum::<f64>()
                            / verified_runs as f64,
                    );
                    let avg_net = round4(total_net / verified_runs as f64);
                    let is_best = best_lvl_by_pair
                        .get(&(prov.clone(), mdl.clone()))
                        .map(|(bl, _)| *bl == lvl)
                        .unwrap_or(false);
                    let verdict = if avg_net < 0.0 {
                        "saturado"
                    } else if is_best {
                        "otimo"
                    } else if avg_net >= 0.005 {
                        "lucrativo"
                    } else {
                        "equilibrio"
                    }
                    .to_string();
                    (
                        (((ok as f64 / verified_runs as f64) * 100.0).round() as u8).min(100),
                        (((rw as f64 / verified_runs as f64) * 100.0).round() as u8).min(100),
                        avg_gross,
                        avg_review,
                        avg_net,
                        verdict,
                    )
                };

            let model_label = crate::active_economy::format_offer_model_label(&mdl);
            FrontierCurvePoint {
                provider: prov,
                local_model: mdl,
                model_label,
                level: lvl,
                level_code: format!("L{lvl}"),
                runs: n,
                unverified_runs,
                verified_runs,
                first_pass_pct,
                rework_pct,
                avg_duration_s: (avg_dur * 10.0).round() / 10.0,
                avg_quality: avg_q.min(100),
                avg_gross_usd: avg_gross,
                avg_review_usd: avg_review,
                avg_net_roi_usd: avg_net,
                total_net_roi_usd: total_net,
                verdict,
            }
        })
        .collect();
    curve.sort_by(|a, b| {
        let a_active = a.local_model.eq_ignore_ascii_case(&active_model);
        let b_active = b.local_model.eq_ignore_ascii_case(&active_model);
        b_active
            .cmp(&a_active)
            .then_with(|| b.runs.cmp(&a.runs))
            .then_with(|| a.provider.cmp(&b.provider))
            .then_with(|| a.local_model.cmp(&b.local_model))
            .then_with(|| a.level.cmp(&b.level))
    });

    let summary_totals = compute_summary_totals(&all_traj, None);
    let summary_totals_7d = compute_summary_totals(&all_traj, Some(7));
    let summary_totals_30d = compute_summary_totals(&all_traj, Some(30));
    let rework_events_caught = summary_totals.rework_events_caught;

    let weekly_coordinator = compute_weekly_coordinator_with_epoch(db, cfg, start_epoch);
    let portfolio_optimizer = crate::portfolio::compute_plan_portfolio_optimizer_with_epoch(
        db,
        cfg,
        !cfg!(test),
        start_epoch,
    );
    let mut insights_pt = build_adaptive_insights(&envelope, &profiles, &curve, rework_events_caught);
    insights_pt.insert(0, weekly_coordinator.coordinator_headline_pt.clone());

    AdaptiveDashboard {
        generated_at: Utc::now().to_rfc3339(),
        active_local_model: active_model,
        currency: cfg.economics.currency.clone(),
        usd_to_brl: cfg.economics.usd_to_brl,
        budget: cfg.resource_budget.clone(),
        weekly_quota: cfg.weekly_quota.clone(),
        weekly_coordinator,
        portfolio_optimizer,
        envelope,
        levels: all_level_specs(),
        profiles,
        curve,
        trajectory: all_traj.into_iter().take(45).collect(),
        telemetry_history: telemetry_history(),
        insights_pt,
        summary_totals,
        summary_totals_7d,
        summary_totals_30d,
    }
}

/// M12-05: Extracts observed rework line count from `rework_reason` (`"({N} linhas)"`).
fn extract_rework_lines_from_reason(reason: Option<&str>) -> Option<usize> {
    let text = reason?;
    let idx = text.find(" linhas)")?;
    let prefix = &text[..idx];
    let open = prefix.rfind('(')?;
    prefix[open + 1..].trim().parse::<usize>().ok().filter(|n| *n > 0)
}

/// M12-03: Computes canonical u4-exact summary totals over all trajectories or a trailing N-day window.
fn compute_summary_totals(
    all_traj: &[AdaptiveTrajectoryRow],
    window_days: Option<i64>,
) -> AdaptiveSummaryTotals {
    let cutoff = window_days.map(|d| Utc::now() - chrono::Duration::days(d));
    let rows: Vec<&AdaptiveTrajectoryRow> = all_traj
        .iter()
        .filter(|t| match cutoff {
            None => true,
            Some(c) => chrono::DateTime::parse_from_rfc3339(&t.created_at)
                .map(|dt| dt.with_timezone(&Utc) >= c)
                .unwrap_or(false),
        })
        .collect();
    let total_trajectories = rows.len();
    let gross_u4: i64 = rows.iter().map(|t| to_u4(t.gross_saved_usd)).sum();
    let review_u4: i64 = rows
        .iter()
        .map(|t| to_u4(t.spec_review_cost_usd) + to_u4(t.rework_cost_usd))
        .sum();
    let energy_u4: i64 = rows.iter().map(|t| to_u4(t.energy_cost_usd)).sum();
    let net_u4: i64 = rows.iter().map(|t| to_u4(t.net_roi_usd)).sum();
    let rework_events_caught = rows.iter().filter(|t| t.rework_detected).count();
    let overall_first_pass_pct = if total_trajectories == 0 {
        100
    } else {
        (((rows.iter().filter(|t| t.first_pass_ok).count() as f64 / total_trajectories as f64)
            * 100.0)
            .round() as u8)
            .min(100)
    };
    let overall_rework_pct = if total_trajectories == 0 {
        0
    } else {
        (((rework_events_caught as f64 / total_trajectories as f64) * 100.0).round() as u8)
            .min(100)
    };
    AdaptiveSummaryTotals {
        total_trajectories,
        total_gross_usd: from_u4(gross_u4),
        total_review_rework_usd: from_u4(review_u4),
        total_energy_usd: from_u4(energy_u4),
        total_net_roi_usd: from_u4(net_u4),
        overall_first_pass_pct,
        overall_rework_pct,
        rework_events_caught,
    }
}

fn provider_sort_rank(p: &str) -> u8 {
    match p {
        "claude" => 0,
        "codex" => 1,
        "gemini" => 2,
        _ => 3,
    }
}

fn build_adaptive_insights(
    env: &BudgetEnvelopeStatus,
    profiles: &[AdaptiveProfileView],
    curve: &[FrontierCurvePoint],
    rework_caught: usize,
) -> Vec<String> {
    let mut out = Vec::new();
    if env.within_budget && env.gpu_idle_opportunity_pct >= 55 && env.active_ai_sessions > 0 {
        out.push(format!(
            "Sua GPU local ficou livre {}% do tempo enquanto {} IA(s) trabalhava(m) em paralelo — o Auto-Dialer está liberando sondas graduais (+1 degrau) dentro do seu teto.",
            env.gpu_idle_opportunity_pct, env.active_ai_sessions
        ));
    } else if let Some(ref block) = env.blocking_reason_pt {
        out.push(format!(
            "Envelope de recursos ativo protegeu seu PC: {block}. Escalada de complexidade pausada automaticamente até liberar folga."
        ));
    }

    if let Some(best) = curve
        .iter()
        .filter(|c| c.runs >= 2 && c.avg_net_roi_usd > 0.0)
        .max_by(|a, b| {
            a.avg_net_roi_usd
                .partial_cmp(&b.avg_net_roi_usd)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    {
        out.push(format!(
            "Melhor ponto econômico comprovado até agora: {} × {} em {} (+US$ {:.3} líquidos/task · {}% 1ª passagem em {} jobs).",
            provider_economics(&best.provider).label,
            best.local_model,
            best.level_code,
            best.avg_net_roi_usd,
            best.first_pass_pct,
            best.runs
        ));
    }

    if let Some(sat) = curve.iter().find(|c| c.verdict == "saturado") {
        out.push(format!(
            "Fronteira atingida em {} × {} ({}): custo de revisão/falhas superou a economia (ROI US$ {:.3}/task) — mantenha este par um degrau abaixo.",
            provider_economics(&sat.provider).label,
            sat.local_model,
            sat.level_code,
            sat.avg_net_roi_usd
        ));
    }

    if rework_caught > 0 {
        out.push(format!(
            "Detector automático de retrabalho interceptou {rework_caught} correção(ões) direta(s) pós-worker e descontou o custo real de revisão do ROI líquido."
        ));
    }

    if out.is_empty() {
        let active_probing = profiles.iter().filter(|p| p.is_active_model && p.probe_level.is_some()).count();
        if active_probing > 0 {
            out.push(format!(
                "{active_probing} provedor(es) com sonda de complexidade aberta — próximos jobs calibrarão automaticamente a fronteira real."
            ));
        } else {
            out.push(
                "Conforme Claude, Codex e Antigravity delegam tarefas locais, o Equinox traça a curva real Complexidade × ROI Líquido e calibra cada provedor individualmente."
                    .to_string(),
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::WorkOrder;

    fn sample_wo(id: &str, by: &str, model: &str, status: &str, saved: i64, spec_len: usize, files: Vec<&str>) -> WorkOrder {
        let now = Utc::now().to_rfc3339();
        WorkOrder {
            id: id.into(),
            title: format!("Task {id}"),
            spec: "x".repeat(spec_len),
            repo_path: "D:/repo".into(),
            files_hint: files.into_iter().map(String::from).collect(),
            verify_cmd: Some("npm test".into()),
            use_worktree: false,
            worktree_path: None,
            branch_name: None,
            requested_by: by.into(),
            assigned_engine: "local".into(),
            escalate_to: None,
            status: status.into(),
            max_steps: 12,
            steps_taken: 4,
            local_tokens_in: 1200,
            local_tokens_out: 600,
            frontier_tokens_saved: saved,
            verify_passed: Some(status != "failed"),
            verify_output: None,
            git_diff: Some("+line\n".repeat(40)),
            summary: Some("done".into()),
            error: if status == "failed" { Some("boom".into()) } else { None },
            local_model: model.into(),
            local_model_label: None,
            task_category: "tests".into(),
            duration_ms: 18_000,
            diff_lines_added: 40,
            diff_lines_removed: 4,
            tool_errors: 0,
            quality_score: if status == "failed" { 20 } else { 94 },
            audit_report: None,
            verified_patch_sha256: None,
            failure_category: None,
            created_at: now.clone(),
            started_at: Some(now.clone()),
            finished_at: Some(now),
        }
    }

    #[test]
    fn adaptive_aimd_promotes_probes_detects_rework_and_locks_sweet_spot() {
        let dir = std::env::temp_dir().join(format!("equinox_adaptive_{}", Uuid::new_v4()));
        let db = Db::open(&dir.join("test.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.local_engine.model = "granite4:tiny-h".into();
        // Relax envelope limits so CI/dev machines always pass budget check deterministically
        cfg.resource_budget.min_free_ram_gb = 0.0;
        cfg.resource_budget.max_vram_pct = 100;
        cfg.resource_budget.max_cpu_pct = 100;
        cfg.resource_budget.max_gpu_util_pct = 100;

        // 1. Three clean L1 wins for codex -> opens L2 probe
        for i in 1..=3 {
            let wo = sample_wo(
                &format!("wo_win_{i}"),
                "codex",
                "granite4:tiny-h",
                "applied",
                28_000,
                1600,
                vec!["src/a.test.ts", "src/b.test.ts"],
            );
            record_work_order_outcome(&db, &cfg, &wo);
        }
        let p = db.get_adaptive_profile("codex", "granite4:tiny-h").unwrap().unwrap();
        assert_eq!(p.current_level, 1);
        assert_eq!(p.probe_level, Some(2));

        // 2. Two clean L2 probe wins -> promotes to L2 and records sweet spot
        for i in 1..=2 {
            let wo = sample_wo(
                &format!("wo_l2_{i}"),
                "codex",
                "granite4:tiny-h",
                "applied",
                45_000,
                3100,
                vec!["src/c.ts", "src/d.ts", "src/c.test.ts"],
            );
            record_work_order_outcome(&db, &cfg, &wo);
        }
        let p2 = db.get_adaptive_profile("codex", "granite4:tiny-h").unwrap().unwrap();
        assert_eq!(p2.current_level, 2);
        assert_eq!(p2.probe_level, None);

        // 3. Rework detector intercepts immediate direct frontier edit to src/c.ts
        let caught = record_possible_rework(&db, &cfg, "codex", &["D:/repo/src/c.ts".into()], 35);
        assert_eq!(caught, 1);
        let trj = db.get_adaptive_trajectory_by_wo("wo_l2_2").unwrap().unwrap();
        assert!(trj.rework_detected);
        assert!(trj.rework_cost_usd > 0.0);

        // 4. Two L2 failures -> demotes back to L1 & locks sweet spot
        for i in 1..=2 {
            let wo = sample_wo(
                &format!("wo_fail_{i}"),
                "codex",
                "granite4:tiny-h",
                "failed",
                0,
                3200,
                vec!["src/x.ts", "src/y.ts", "src/z.ts"],
            );
            record_work_order_outcome(&db, &cfg, &wo);
        }
        let p3 = db.get_adaptive_profile("codex", "granite4:tiny-h").unwrap().unwrap();
        assert_eq!(p3.current_level, 1);
        assert_eq!(p3.sweet_spot_level, Some(1));

        // 5. Dashboard & real-world ROI summary populate cleanly
        let dash = build_adaptive_dashboard(&db, &cfg);
        assert!(dash.summary_totals.total_trajectories >= 7);
        assert!(dash.summary_totals.rework_events_caught >= 1);
        assert!(!dash.curve.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn weekly_quota_staggered_resets_and_trio_bundles_work() {
        let dir = std::env::temp_dir().join(format!("equinox_weekly_{}", Uuid::new_v4()));
        let db = Db::open(&dir.join("test.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.weekly_quota.apply_bundle("trio_20", &mut cfg.economics);
        assert_eq!(cfg.weekly_quota.plan_bundle, "trio_20");
        assert!((cfg.economics.claude_monthly_usd - 20.0).abs() < 0.01);
        assert!((cfg.economics.codex_monthly_usd - 20.0).abs() < 0.01);
        assert!((cfg.economics.gemini_monthly_usd - 20.0).abs() < 0.01);

        let wq = compute_weekly_coordinator(&db, &cfg);
        assert_eq!(wq.providers.len(), 3);
        assert_eq!(wq.distinct_reset_days, 3);
        assert!((wq.total_monthly_usd - 60.0).abs() < 0.01);
        assert!(wq.trio_economics_note_pt.contains("Trio Smart"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cycle18_typed_infrastructure_failure_never_penalizes_aimd() {
        let dir = std::env::temp_dir().join(format!("eq_c18_aimd_{}", Uuid::new_v4().simple()));
        let db = Db::open(&dir.join("test.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.local_engine.model = "rnj-1:latest".into();

        // Fail with arbitrary prose that prose heuristics wouldn't recognize, PLUS steps_taken = 4,
        // but explicitly tagged as Infrastructure at the originating failure site!
        let mut wo = sample_wo("wo_infra_typed", "claude", "rnj-1:latest", "failed", 0, 1200, vec!["a.ts"]);
        wo.error = Some("opaque daemon hiccup #42".into());
        wo.failure_category = Some(WorkOrderFailureCategory::Infrastructure);
        record_work_order_outcome(&db, &cfg, &wo);
        assert!(
            db.list_all_adaptive_trajectory().unwrap().is_empty(),
            "Typed Infrastructure failures MUST NOT pollute trajectory or demote AIMD!"
        );

        let mut wo_scope = sample_wo("wo_scope_typed", "claude", "rnj-1:latest", "failed", 0, 1200, vec!["a.ts"]);
        wo_scope.error = Some("policy limit reached".into());
        wo_scope.failure_category = Some(WorkOrderFailureCategory::ScopeGate);
        record_work_order_outcome(&db, &cfg, &wo_scope);
        assert!(db.list_all_adaptive_trajectory().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn magnitude_p1_effective_allowance_uses_coder_model_consistently() {
        let dir = std::env::temp_dir().join(format!("eq_mag_p1_aimd_{}", Uuid::new_v4().simple()));
        let db = Db::open(&dir.join("test.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.local_engine.model = "granite4:tiny-h".into();
        cfg.local_engine.coder_model = Some("qwen3-coder-30b-a3b".into());
        cfg.local_engine.coder_backend = Some("magnitude".into());

        // Lock coder model to L2 while fast model stays at default L1
        let updated = update_profile_action(
            &db,
            &cfg,
            UpdateProfileReq {
                provider: "codex".into(),
                local_model: None, // MUST default to coder_model!
                action: "set_level".into(),
                level: Some(2),
            },
        )
        .unwrap();
        assert_eq!(updated.local_model, "qwen3-coder-30b-a3b");
        assert_eq!(updated.current_level, 2);

        let allow = effective_allowance_for(&db, &cfg, "codex");
        assert_eq!(
            allow.local_model, "qwen3-coder-30b-a3b",
            "P1: effective_allowance_for MUST track coder_model, not fast model!"
        );
        assert_eq!(allow.effective_level, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unverified_succeeded_delivery_is_neutral_and_never_saturates_curve() {
        let dir = std::env::temp_dir().join(format!("eq_unver_neutral_{}", Uuid::new_v4().simple()));
        let db = Db::open(&dir.join("test.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.local_engine.model = "qwen4-test".into();
        cfg.resource_budget.min_free_ram_gb = 0.0;
        cfg.resource_budget.max_vram_pct = 100;
        cfg.resource_budget.max_cpu_pct = 100;
        cfg.resource_budget.max_gpu_util_pct = 100;

        let mut wo = sample_wo("wo_unver_1", "codex", "qwen4-test", "succeeded", 0, 900, vec!["tests/a.py"]);
        wo.verify_cmd = None;
        wo.verify_passed = None;
        db.insert_work_order(&wo).unwrap();

        record_work_order_outcome(&db, &cfg, &wo);

        let trj = db.get_adaptive_trajectory_by_wo("wo_unver_1").unwrap().unwrap();
        assert_eq!(trj.gross_saved_usd, 0.0);
        assert_eq!(trj.spec_review_cost_usd, 0.0);
        assert_eq!(trj.net_roi_usd, 0.0);
        assert!(!trj.first_pass_ok);

        let prof = db.get_adaptive_profile("codex", "qwen4-test").unwrap().unwrap();
        assert_eq!(prof.consecutive_losses, 0, "unverified succeeded must not increment losses");
        assert_eq!(prof.current_level, 1, "unverified succeeded must not demote level");

        let dash = build_adaptive_dashboard(&db, &cfg);
        let pt = dash
            .curve
            .iter()
            .find(|c| c.provider == "codex" && c.local_model == "qwen4-test")
            .expect("curve point expected");
        assert_eq!(pt.runs, 1);
        assert_eq!(pt.unverified_runs, 1);
        assert_eq!(pt.verified_runs, 0);
        assert_eq!(pt.verdict, "calibrando");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn idle_recovery_probe_lifts_cooled_down_l0_profile_to_l1() {
        let dir = std::env::temp_dir().join(format!("eq_rec_probe_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.local_engine.coder_model = Some("qwen4-test".into());
        cfg.resource_budget.allow_probe_when_idle = true;
        cfg.resource_budget.max_level_cap = 4;

        let mut p = default_profile("codex", "qwen4-test");
        p.current_level = 0;
        p.probe_level = None;
        p.cooldown_until = Some((Utc::now() - ChronoDuration::minutes(5)).to_rfc3339());
        db.upsert_adaptive_profile(&p).unwrap();

        assert!(!maybe_open_idle_recovery_probe(&db, &cfg, "codex", 3), "must wait until idle >= 6m");
        assert!(maybe_open_idle_recovery_probe(&db, &cfg, "codex", 8));
        let updated = db.get_adaptive_profile("codex", "qwen4-test").unwrap().unwrap();
        assert_eq!(updated.probe_level, Some(1));

        // Respects manual override
        let mut m = default_profile("claude", "qwen4-test");
        m.current_level = 0;
        m.manual_override_level = Some(0);
        db.upsert_adaptive_profile(&m).unwrap();
        assert!(!maybe_open_idle_recovery_probe(&db, &cfg, "claude", 15));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_r34_rework_rollback_monotonic_upsert_and_no_older_wo_fallthrough() {
        let dir = std::env::temp_dir().join(format!("eq_r34_rew_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();
        let cfg = EquinoxConfig::default();

        // Insert two overlapping succeeded WOs (`wo_old` then `wo_new`) touching `src/dup.rs`.
        let mut wo_old = sample_wo(
            "wo_r34_old",
            "codex",
            "qwen4-test",
            "succeeded",
            12_000,
            600,
            vec!["src/dup.rs"],
        );
        wo_old.quality_score = 90;
        wo_old.created_at = (Utc::now() - ChronoDuration::seconds(90)).to_rfc3339();
        wo_old.finished_at = Some((Utc::now() - ChronoDuration::seconds(85)).to_rfc3339());
        db.insert_work_order(&wo_old).unwrap();
        record_work_order_outcome(&db, &cfg, &wo_old);

        let mut wo_new = sample_wo(
            "wo_r34_new",
            "codex",
            "qwen4-test",
            "succeeded",
            12_000,
            600,
            vec!["src/dup.rs"],
        );
        wo_new.quality_score = 90;
        wo_new.created_at = (Utc::now() - ChronoDuration::seconds(20)).to_rfc3339();
        wo_new.finished_at = Some((Utc::now() - ChronoDuration::seconds(15)).to_rfc3339());
        db.insert_work_order(&wo_new).unwrap();
        record_work_order_outcome(&db, &cfg, &wo_new);

        // Part A (Codex R34 P2 #5 + P2 #7): Move `wo_new` into `applying_pre`.
        // Rework hook MUST roll back without burning `wo_new`'s trajectory AND MUST NOT fall
        // through to penalize `wo_old`!
        assert!(db.claim_work_order_for_apply(&wo_new.id).unwrap());
        let caught_during_apply =
            record_possible_rework(&db, &cfg, "codex", &["D:/repo/src/dup.rs".into()], 20);
        assert_eq!(caught_during_apply, 0);
        let trj_new_mid = db.get_adaptive_trajectory_by_wo(&wo_new.id).unwrap().unwrap();
        assert!(!trj_new_mid.rework_detected, "P2 #5: failed WO penalty MUST roll back trajectory claim!");
        assert!(trj_new_mid.first_pass_ok);
        let wo_old_mid = db.get_work_order(&wo_old.id).unwrap().unwrap();
        assert_eq!(wo_old_mid.quality_score, 90, "P2 #7: lost/applying claim on newest WO MUST NOT fall through to older WO!");

        // Release `wo_new` back to `succeeded`, then charge rework once -> succeeds cleanly (`90 -> 55`).
        assert!(db.release_applying_claim_to_succeeded(&wo_new.id).unwrap());
        let caught_once =
            record_possible_rework(&db, &cfg, "codex", &["D:/repo/src/dup.rs".into()], 20);
        assert_eq!(caught_once, 1);
        let wo_new_after = db.get_work_order(&wo_new.id).unwrap().unwrap();
        assert_eq!(wo_new_after.quality_score, 55);
        let trj_new_after = db.get_adaptive_trajectory_by_wo(&wo_new.id).unwrap().unwrap();
        assert!(trj_new_after.rework_detected);
        assert!(!trj_new_after.first_pass_ok);
        assert_eq!(
            trj_new_after.quality_score, 55,
            "Codex R48 P2 #5: adaptive_trajectory.quality_score MUST synchronize with penalized work_orders.quality_score (55)!"
        );

        // Part B (Codex R34 P2 #6 + R48 P2 #5): Stale `upsert_adaptive_trajectory` (with
        // `rework_detected=false, first_pass_ok=true, quality_score=90, applied=true`) MUST
        // preserve `rework_detected=true, first_pass_ok=false, quality_score=55` while advancing `applied=true`!
        let mut stale_trj = trj_new_mid.clone();
        stale_trj.applied = true;
        stale_trj.rework_detected = false;
        stale_trj.first_pass_ok = true;
        stale_trj.quality_score = 90;
        stale_trj.rework_cost_usd = 0.0;
        db.upsert_adaptive_trajectory(&stale_trj).unwrap();
        let trj_monotonic = db.get_adaptive_trajectory_by_wo(&wo_new.id).unwrap().unwrap();
        assert!(trj_monotonic.applied, "applied must still advance monotonically to true");
        assert!(trj_monotonic.rework_detected, "P2 #6: stale upsert MUST NOT clear rework_detected!");
        assert!(!trj_monotonic.first_pass_ok, "P2 #6: stale upsert MUST NOT restore first_pass_ok!");
        assert_eq!(
            trj_monotonic.quality_score, 55,
            "Codex R48 P2 #5: stale upsert MUST preserve penalized quality_score=55!"
        );
        assert!(trj_monotonic.rework_cost_usd > 0.0, "P2 #6: stale upsert MUST preserve rework_cost_usd!");

        // Codex R49 P2 #4: Calling `record_work_order_outcome` with the STALE `wo_new` (loaded
        // earlier with quality_score=90!) OR calling `upsert_adaptive_trajectory` with
        // `rework_detected=true, quality_score=90` MUST NEVER resurrect quality_score above 55!
        record_work_order_outcome(&db, &cfg, &wo_new);
        assert_eq!(
            db.get_adaptive_trajectory_by_wo(&wo_new.id).unwrap().unwrap().quality_score,
            55,
            "Codex R49 P2 #4: stale record_work_order_outcome MUST NOT resurrect quality_score=90 over penalized 55!"
        );
        {
            let mut drift = trj_monotonic.clone();
            drift.quality_score = 90;
            db.upsert_adaptive_trajectory(&drift).unwrap();
            assert_eq!(
                db.get_adaptive_trajectory_by_wo(&wo_new.id).unwrap().unwrap().quality_score,
                55,
                "Codex R49 P2 #4: UPSERT with rework_detected=true MUST monotonically preserve MIN(55, 90)!"
            );
            // Simulate pre-upgrade historical SQLite drift directly, then verify startup reconciliation heals it!
            let raw_conn = rusqlite::Connection::open(dir.join("test.db")).unwrap();
            raw_conn
                .execute(
                    "UPDATE adaptive_trajectory SET quality_score = 90 WHERE work_order_id = ?1",
                    rusqlite::params![&wo_new.id],
                )
                .unwrap();
            assert_eq!(
                db.get_adaptive_trajectory_by_wo(&wo_new.id).unwrap().unwrap().quality_score,
                90
            );
            let healed = reconcile_adaptive_trajectories_in_db(&db, &cfg);
            assert!(healed >= 1);
            assert_eq!(
                db.get_adaptive_trajectory_by_wo(&wo_new.id).unwrap().unwrap().quality_score,
                55,
                "Codex R48 P2 #5: startup reconciliation MUST heal stale adaptive_trajectory.quality_score back to 55!"
            );

            // Codex R49 P2 #5: Unverified `succeeded` work order (`verify_passed=None`,
            // `rework_detected=false`, authoritative quality=65, stale trajectory quality=94)
            // MUST ALSO have its quality_score synchronized during reconciliation!
            let mut wo_unv = sample_wo(
                "wo_r49_unv_score",
                "codex",
                "qwen4-test",
                "succeeded",
                8_000,
                500,
                vec!["src/unv.rs"],
            );
            wo_unv.verify_passed = None;
            wo_unv.quality_score = 65;
            db.insert_work_order(&wo_unv).unwrap();
            record_work_order_outcome(&db, &cfg, &wo_unv);
            raw_conn
                .execute(
                    "UPDATE adaptive_trajectory SET quality_score = 94 WHERE work_order_id = ?1",
                    rusqlite::params![&wo_unv.id],
                )
                .unwrap();
            drop(raw_conn);
            assert_eq!(
                db.get_adaptive_trajectory_by_wo(&wo_unv.id).unwrap().unwrap().quality_score,
                94
            );
            let healed_unv = reconcile_adaptive_trajectories_in_db(&db, &cfg);
            assert!(healed_unv >= 1);
            assert_eq!(
                db.get_adaptive_trajectory_by_wo(&wo_unv.id).unwrap().unwrap().quality_score,
                65,
                "Codex R49 P2 #5: reconciliation MUST sync unverified succeeded quality_score (94 -> 65)!"
            );
        }

        // Part C (Codex R34 P2 #6 + #7): Duplicate hook after rework MUST NOT double-charge
        // `wo_new` (90 -> 55 -> 27) AND MUST NOT fall through to penalize `wo_old`!
        let caught_dup =
            record_possible_rework(&db, &cfg, "codex", &["D:/repo/src/dup.rs".into()], 20);
        assert_eq!(caught_dup, 0);
        assert_eq!(db.get_work_order(&wo_new.id).unwrap().unwrap().quality_score, 55);
        assert_eq!(db.get_work_order(&wo_old.id).unwrap().unwrap().quality_score, 90);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_r35_reconcile_skips_applying_pre_and_preserves_first_pass_ok() {
        let dir = std::env::temp_dir().join(format!("eq_r35_rec_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();
        let cfg = EquinoxConfig::default();

        let mut wo = sample_wo(
            "wo_r35_apply_pre",
            "codex",
            "qwen4-test",
            "succeeded",
            15_000,
            700,
            vec!["src/apply.rs"],
        );
        wo.quality_score = 90;
        db.insert_work_order(&wo).unwrap();
        record_work_order_outcome(&db, &cfg, &wo);
        let trj_before = db.get_adaptive_trajectory_by_wo(&wo.id).unwrap().unwrap();
        assert!(trj_before.first_pass_ok);
        assert!(trj_before.gross_saved_usd > 0.0);

        // Simulate daemon crash mid-`applying_pre`: startup reconciliation MUST skip transient
        // `applying_pre` status so it NEVER corrupts `first_pass_ok=1` / `gross_saved_usd > 0`!
        assert!(db.claim_work_order_for_apply(&wo.id).unwrap());
        let _ = reconcile_adaptive_trajectories_in_db(&db, &cfg);
        let trj_mid = db.get_adaptive_trajectory_by_wo(&wo.id).unwrap().unwrap();
        assert!(
            trj_mid.first_pass_ok,
            "Codex R35 P2 #7: reconcile MUST NOT corrupt applying_pre first_pass_ok to false!"
        );
        assert!(
            trj_mid.gross_saved_usd > 0.0,
            "Codex R35 P2 #7: reconcile MUST NOT zero applying_pre gross_saved_usd!"
        );

        // Recover abandoned `applying_pre -> succeeded` and verify trajectory stays intact!
        let reaped = db.reap_orphaned_work_orders().unwrap();
        assert!(reaped >= 1);
        assert_eq!(db.get_work_order(&wo.id).unwrap().unwrap().status, "succeeded");
        let _ = reconcile_adaptive_trajectories_in_db(&db, &cfg);
        let trj_after = db.get_adaptive_trajectory_by_wo(&wo.id).unwrap().unwrap();
        assert_eq!(trj_after.first_pass_ok, true);
        assert!(trj_after.gross_saved_usd > 0.0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_r36_rework_isolates_same_relative_path_across_distinct_repos() {
        let dir = std::env::temp_dir().join(format!("eq_r36_repo_{}", uuid::Uuid::new_v4().simple()));
        let repo_a = dir.join("repo_a");
        let repo_b = dir.join("repo_b");
        std::fs::create_dir_all(repo_a.join("src")).unwrap();
        std::fs::create_dir_all(repo_b.join("src")).unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();
        let cfg = EquinoxConfig::default();

        // Older WO in `repo_a/src/lib.rs`, newer WO in `repo_b/src/lib.rs` (same 2-segment tail!).
        let mut wo_a = sample_wo(
            "wo_r36_a",
            "codex",
            "qwen4-test",
            "succeeded",
            12_000,
            600,
            vec!["src/lib.rs"],
        );
        wo_a.repo_path = repo_a.to_string_lossy().to_string();
        wo_a.quality_score = 90;
        wo_a.created_at = (Utc::now() - ChronoDuration::seconds(90)).to_rfc3339();
        wo_a.finished_at = Some((Utc::now() - ChronoDuration::seconds(85)).to_rfc3339());
        db.insert_work_order(&wo_a).unwrap();
        record_work_order_outcome(&db, &cfg, &wo_a);

        let mut wo_b = sample_wo(
            "wo_r36_b",
            "codex",
            "qwen4-test",
            "succeeded",
            12_000,
            600,
            vec!["src/lib.rs"],
        );
        wo_b.repo_path = repo_b.to_string_lossy().to_string();
        wo_b.quality_score = 90;
        wo_b.created_at = (Utc::now() - ChronoDuration::seconds(20)).to_rfc3339();
        wo_b.finished_at = Some((Utc::now() - ChronoDuration::seconds(15)).to_rfc3339());
        db.insert_work_order(&wo_b).unwrap();
        record_work_order_outcome(&db, &cfg, &wo_b);

        // 1. Editing `repo_a/src/lib.rs` MUST penalize `wo_a` and leave `wo_b` completely untouched
        // (even though `wo_b` is newer and shares the exact same `src/lib.rs` tail!).
        let caught_a = record_possible_rework_in_repo(
            &db,
            &cfg,
            "codex",
            Some(&repo_a.join("src")),
            &["lib.rs".into()],
            25,
        );
        assert_eq!(caught_a, 1);
        assert_eq!(db.get_work_order("wo_r36_a").unwrap().unwrap().quality_score, 55);
        assert_eq!(db.get_work_order("wo_r36_b").unwrap().unwrap().quality_score, 90);

        // 2. Editing `repo_c/src/lib.rs` (unrelated repo) MUST NOT penalize `wo_b`!
        let repo_c = dir.join("repo_c");
        std::fs::create_dir_all(repo_c.join("src")).unwrap();
        let caught_c = record_possible_rework_in_repo(
            &db,
            &cfg,
            "codex",
            Some(&repo_c),
            &["src/lib.rs".into()],
            25,
        );
        assert_eq!(caught_c, 0);
        assert_eq!(db.get_work_order("wo_r36_b").unwrap().unwrap().quality_score, 90);

        // 3. Editing `repo_b/src/lib.rs` directly via absolute path penalizes `wo_b` cleanly.
        let caught_b = record_possible_rework_in_repo(
            &db,
            &cfg,
            "codex",
            None,
            &[repo_b.join("src").join("lib.rs").to_string_lossy().to_string()],
            25,
        );
        assert_eq!(caught_b, 1);
        assert_eq!(db.get_work_order("wo_r36_b").unwrap().unwrap().quality_score, 55);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_r37_rework_skips_unapplied_worktree_and_reconcile_heals_applied_flag() {
        let dir = std::env::temp_dir().join(format!("eq_r37_wt_{}", uuid::Uuid::new_v4().simple()));
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();
        let cfg = EquinoxConfig::default();

        // 1. Isolated worktree WO (`use_worktree=true`, `status="succeeded"` -> `applied=false`):
        // frontier editing `repo/src/lib.rs` MUST NOT penalize an unapplied isolated worktree!
        let mut wo_iso = sample_wo(
            "wo_r37_iso",
            "codex",
            "qwen4-test",
            "succeeded",
            12_000,
            600,
            vec!["src/lib.rs"],
        );
        wo_iso.repo_path = repo.to_string_lossy().to_string();
        wo_iso.use_worktree = true;
        wo_iso.quality_score = 92;
        db.insert_work_order(&wo_iso).unwrap();
        record_work_order_outcome(&db, &cfg, &wo_iso);
        assert!(!db.get_adaptive_trajectory_by_wo("wo_r37_iso").unwrap().unwrap().applied);

        let caught_before_apply = record_possible_rework_in_repo(
            &db,
            &cfg,
            "codex",
            Some(&repo),
            &["src/lib.rs".into()],
            25,
        );
        assert_eq!(
            caught_before_apply, 0,
            "Codex R37 P2 #10: unapplied isolated worktree MUST NOT be penalized as rework!"
        );
        assert_eq!(db.get_work_order("wo_r37_iso").unwrap().unwrap().quality_score, 92);

        // 2. Crash recovery (`finalize_applied_work_order` succeeded, daemon died before
        // `record_work_order_applied`): startup `reconcile_adaptive_trajectories_in_db` MUST
        // heal `applied = true` in SQLite!
        assert!(db.claim_work_order_for_apply("wo_r37_iso").unwrap());
        assert!(db.mark_work_order_applying_post("wo_r37_iso").unwrap());
        let mut wo_applied = db.get_work_order("wo_r37_iso").unwrap().unwrap();
        wo_applied.status = "applied".into();
        wo_applied.worktree_path = None;
        assert!(db.finalize_applied_work_order(&wo_applied).unwrap());
        assert!(!db.get_adaptive_trajectory_by_wo("wo_r37_iso").unwrap().unwrap().applied);

        let healed = reconcile_adaptive_trajectories_in_db(&db, &cfg);
        assert!(healed >= 1, "Codex R37 P2 #11: startup reconciliation MUST heal stale applied=false!");
        assert!(db.get_adaptive_trajectory_by_wo("wo_r37_iso").unwrap().unwrap().applied);

        // Now that it IS applied to checkout, frontier rework IS detected cleanly.
        let caught_after_apply = record_possible_rework_in_repo(
            &db,
            &cfg,
            "codex",
            Some(&repo),
            &["src/lib.rs".into()],
            25,
        );
        assert_eq!(caught_after_apply, 1);

        // 3. Codex R42 P2: Cleaning an orphaned scratch worktree MUST clear `worktree_path` while
        // preserving `use_worktree = true`, so startup reconciliation NEVER marks it `applied=true`!
        let mut wo_scratch = sample_wo(
            "wo_r42_scratch",
            "codex",
            "qwen4-test",
            "succeeded",
            12_000,
            600,
            vec!["src/scratch.rs"],
        );
        wo_scratch.repo_path = dir.join("gone_repo").to_string_lossy().to_string();
        wo_scratch.use_worktree = true;
        wo_scratch.worktree_path = Some(dir.join("gone_wt").to_string_lossy().to_string());
        db.insert_work_order(&wo_scratch).unwrap();
        record_work_order_outcome(&db, &cfg, &wo_scratch);
        assert_eq!(db.clear_orphaned_scratch_worktrees().unwrap(), 1);
        let wo_scratch_after = db.get_work_order("wo_r42_scratch").unwrap().unwrap();
        assert!(wo_scratch_after.use_worktree, "Codex R42 P2: use_worktree provenance must stay true!");
        assert!(wo_scratch_after.worktree_path.is_none());
        let _ = reconcile_adaptive_trajectories_in_db(&db, &cfg);
        assert!(
            !db.get_adaptive_trajectory_by_wo("wo_r42_scratch").unwrap().unwrap().applied,
            "Codex R42 P2: unapplied isolated scratch WO MUST NOT become applied=true after directory cleanup!"
        );

        // 4. Codex R44 P2 #5: Re-opening a second `Db::open(...)` while a verified WO is in
        // `applying_pre` MUST NOT zero `events.tokens_saved` or `adaptive_trajectory` savings!
        let mut wo_ap = sample_wo(
            "wo_r44_ap",
            "codex",
            "qwen4-test",
            "succeeded",
            14_000,
            600,
            vec!["src/ap.rs"],
        );
        wo_ap.repo_path = repo.to_string_lossy().to_string();
        db.insert_work_order(&wo_ap).unwrap();
        let _ = db.log_event_with_wo("offload", "codex", "Work Order Task wo_r44_ap (succeeded)", "ok", 500, 14_000, Some("wo_r44_ap"));
        record_work_order_outcome(&db, &cfg, &wo_ap);
        assert!(db.claim_work_order_for_apply("wo_r44_ap").unwrap());
        let db2 = Db::open(&dir.join("test.db")).unwrap();
        let trj_ap = db2.get_adaptive_trajectory_by_wo("wo_r44_ap").unwrap().unwrap();
        assert!(trj_ap.first_pass_ok && trj_ap.gross_saved_usd > 0.0, "Codex R44 P2 #5: Db::open during applying_pre MUST NOT zero trajectory savings!");
        let evs = db2.list_events(20).unwrap();
        assert!(
            evs.iter().any(|e| e.title.contains("wo_r44_ap") && e.tokens_saved == 14_000),
            "Codex R44 P2 #5: Db::open during applying_pre MUST NOT zero offload event tokens_saved!"
        );
        drop(db2);

        // 5. Codex R44 P2 #8: Multi-file patch touching [a.rs, b.rs] where newer WO(a.rs) was
        // already claimed for rework MUST STILL charge legitimate rework on older WO(b.rs)!
        let mut wo_b = sample_wo("wo_r44_b", "codex", "qwen4-test", "succeeded", 10_000, 500, vec!["src/b.rs"]);
        wo_b.repo_path = repo.to_string_lossy().to_string();
        wo_b.created_at = (Utc::now() - ChronoDuration::seconds(60)).to_rfc3339();
        wo_b.finished_at = Some((Utc::now() - ChronoDuration::seconds(55)).to_rfc3339());
        db.insert_work_order(&wo_b).unwrap();
        record_work_order_outcome(&db, &cfg, &wo_b);

        let mut wo_a = sample_wo("wo_r44_a", "codex", "qwen4-test", "succeeded", 10_000, 500, vec!["src/a.rs"]);
        wo_a.repo_path = repo.to_string_lossy().to_string();
        wo_a.created_at = (Utc::now() - ChronoDuration::seconds(20)).to_rfc3339();
        wo_a.finished_at = Some((Utc::now() - ChronoDuration::seconds(15)).to_rfc3339());
        db.insert_work_order(&wo_a).unwrap();
        record_work_order_outcome(&db, &cfg, &wo_a);

        // Claim rework on `a.rs` first, then send a multi-file patch touching BOTH `a.rs` and `b.rs`!
        assert_eq!(record_possible_rework_in_repo(&db, &cfg, "codex", Some(&repo), &["src/a.rs".into()], 20), 1);
        assert_eq!(
            record_possible_rework_in_repo(&db, &cfg, "codex", Some(&repo), &["src/a.rs".into(), "src/b.rs".into()], 20),
            1,
            "Codex R44 P2 #8: already-claimed a.rs MUST NOT suppress rework accounting for b.rs!"
        );
        assert!(db.get_adaptive_trajectory_by_wo("wo_r44_b").unwrap().unwrap().rework_detected);

        // 6. Codex R45 P2 #9: Multi-file `apply_patch` changing 100 lines in `big.rs` and 5 lines
        // in `small.rs` MUST charge each previously unclaimed trajectory ONLY for its own file!
        let mut wo_big = sample_wo("wo_r45_big", "codex", "qwen4-test", "succeeded", 10_000, 500, vec!["src/big.rs"]);
        wo_big.repo_path = repo.to_string_lossy().to_string();
        wo_big.created_at = (Utc::now() - ChronoDuration::seconds(30)).to_rfc3339();
        wo_big.finished_at = Some((Utc::now() - ChronoDuration::seconds(25)).to_rfc3339());
        db.insert_work_order(&wo_big).unwrap();
        record_work_order_outcome(&db, &cfg, &wo_big);

        let mut wo_small = sample_wo("wo_r45_small", "codex", "qwen4-test", "succeeded", 10_000, 500, vec!["src/small.rs"]);
        wo_small.repo_path = repo.to_string_lossy().to_string();
        wo_small.created_at = (Utc::now() - ChronoDuration::seconds(10)).to_rfc3339();
        wo_small.finished_at = Some((Utc::now() - ChronoDuration::seconds(5)).to_rfc3339());
        db.insert_work_order(&wo_small).unwrap();
        record_work_order_outcome(&db, &cfg, &wo_small);

        let mut patch = String::from("*** Begin Patch\n*** Update File: src/big.rs\n@@\n");
        for i in 0..100 {
            patch.push_str(&format!("+let big_{i} = {i};\n"));
        }
        patch.push_str("*** Update File: src/small.rs\n@@\n");
        for i in 0..5 {
            patch.push_str(&format!("+let small_{i} = {i};\n"));
        }
        patch.push_str("*** End Patch\n");
        let payload = serde_json::json!({
            "cwd": repo.to_string_lossy().to_string(),
            "tool_name": "apply_patch",
            "tool_input": { "patch": patch }
        });
        let insp = crate::hooks::parse_tool_inspection(&crate::hooks::HookProvider::Codex, &payload);
        assert_eq!(insp.changed_lines, 105);
        assert_eq!(
            insp.target_file_edits,
            vec![
                crate::hooks::TargetFileEdit {
                    aliases: vec!["src/big.rs".to_string()],
                    changed_lines: 100
                },
                crate::hooks::TargetFileEdit {
                    aliases: vec!["src/small.rs".to_string()],
                    changed_lines: 5
                }
            ]
        );
        let caught_multi = record_possible_rework_in_repo_with_edits(
            &db,
            &cfg,
            "codex",
            Some(&repo),
            &insp.target_file_edits,
            &insp.target_paths,
            insp.changed_lines,
        );
        assert_eq!(caught_multi, 2);
        let pe = provider_economics("codex");
        let expected_big = round4((canonical_rework_tokens(100) / 1_000_000.0) * pe.review_usd_per_1m);
        let expected_small = round4((canonical_rework_tokens(5) / 1_000_000.0) * pe.review_usd_per_1m);
        let trj_big = db.get_adaptive_trajectory_by_wo("wo_r45_big").unwrap().unwrap();
        let trj_small = db.get_adaptive_trajectory_by_wo("wo_r45_small").unwrap().unwrap();
        assert!(
            (trj_big.rework_cost_usd - expected_big).abs() < 1e-6,
            "Codex R45 P2 #9: big.rs trajectory must be charged for 100 lines ({expected_big}), got {}",
            trj_big.rework_cost_usd
        );
        assert!(
            (trj_small.rework_cost_usd - expected_small).abs() < 1e-6,
            "Codex R45 P2 #9: small.rs trajectory must be charged for 5 lines ({expected_small}), got {}",
            trj_small.rework_cost_usd
        );
        assert!(trj_big.rework_reason.as_deref().unwrap_or("").contains("(100 linhas)"));
        assert!(trj_small.rework_reason.as_deref().unwrap_or("").contains("(5 linhas)"));

        // 7. Codex R46 P2 #9 (Rename / Move + Trailing Whitespace):
        // (a) `*** Move to:` MUST count the moved hunk ONCE (100 lines, NEVER 200!) even when the
        //     matched trajectory touched both source and destination paths!
        let mut wo_mv = sample_wo(
            "wo_r46_mv",
            "codex",
            "qwen4-test",
            "succeeded",
            10_000,
            500,
            vec!["src/mv_old.rs", "src/mv_new.rs"],
        );
        wo_mv.repo_path = repo.to_string_lossy().to_string();
        wo_mv.created_at = (Utc::now() - ChronoDuration::seconds(8)).to_rfc3339();
        wo_mv.finished_at = Some((Utc::now() - ChronoDuration::seconds(4)).to_rfc3339());
        db.insert_work_order(&wo_mv).unwrap();
        record_work_order_outcome(&db, &cfg, &wo_mv);
        let mut mv_patch = String::from("*** Begin Patch\n*** Update File: src/mv_old.rs\n*** Move to: src/mv_new.rs\n@@\n");
        for i in 0..100 {
            mv_patch.push_str(&format!("+let mv_{i} = {i};\n"));
        }
        mv_patch.push_str("*** End Patch\n");
        let mv_insp = crate::hooks::parse_tool_inspection(
            &crate::hooks::HookProvider::Codex,
            &serde_json::json!({
                "cwd": repo.to_string_lossy().to_string(),
                "tool_name": "apply_patch",
                "tool_input": { "patch": mv_patch }
            }),
        );
        assert_eq!(mv_insp.target_file_edits.len(), 1);
        assert_eq!(mv_insp.target_file_edits[0].changed_lines, 100);
        assert_eq!(
            record_possible_rework_in_repo_with_edits(
                &db,
                &cfg,
                "codex",
                Some(&repo),
                &mv_insp.target_file_edits,
                &mv_insp.target_paths,
                mv_insp.changed_lines,
            ),
            1
        );
        let trj_mv = db.get_adaptive_trajectory_by_wo("wo_r46_mv").unwrap().unwrap();
        assert!(
            (trj_mv.rework_cost_usd - expected_big).abs() < 1e-6,
            "Codex R46 P2 #9: moved file MUST be charged ONCE (100 lines = {expected_big}), got {}",
            trj_mv.rework_cost_usd
        );
        assert!(trj_mv.rework_reason.as_deref().unwrap_or("").contains("(100 linhas)"));

        // (b) Structured edit targeting `"src/exact.rs "` (trailing space) MUST preserve the exact
        //     filename verbatim (NEVER trimming to alias `"src/exact.rs"`!).
        let mut wo_exact = sample_wo(
            "wo_r46_exact",
            "codex",
            "qwen4-test",
            "succeeded",
            10_000,
            500,
            vec!["src/exact.rs"],
        );
        wo_exact.repo_path = repo.to_string_lossy().to_string();
        wo_exact.created_at = (Utc::now() - ChronoDuration::seconds(6)).to_rfc3339();
        wo_exact.finished_at = Some((Utc::now() - ChronoDuration::seconds(3)).to_rfc3339());
        db.insert_work_order(&wo_exact).unwrap();
        record_work_order_outcome(&db, &cfg, &wo_exact);
        let ws_insp = crate::hooks::parse_tool_inspection(
            &crate::hooks::HookProvider::Claude,
            &serde_json::json!({
                "cwd": repo.to_string_lossy().to_string(),
                "tool_name": "Edit",
                "tool_input": {
                    "file_path": "src/exact.rs ",
                    "old_string": "a\nb\nc\nd\ne\n",
                    "new_string": "1\n2\n3\n4\n5\n6\n"
                }
            }),
        );
        assert_eq!(
            ws_insp.target_file_edits[0].aliases,
            vec!["src/exact.rs ".to_string()],
            "Codex R46 P2 #9: structured filename MUST preserve trailing whitespace verbatim!"
        );
        let caught_ws = record_possible_rework_in_repo_with_edits(
            &db,
            &cfg,
            "codex",
            Some(&repo),
            &ws_insp.target_file_edits,
            &ws_insp.target_paths,
            ws_insp.changed_lines,
        );
        assert_eq!(
            caught_ws, 0,
            "Codex R46 P2 #9: edit to `src/exact.rs ` MUST NOT penalize owner of `src/exact.rs`!"
        );

        // 8. Codex R47 P2 #8: Inside a structured `*** Update File:` section, removing 4 SQL
        // comment lines beginning with `--` produces 4 lines starting with `---`, which MUST be
        // counted as 4 real changed lines (NOT skipped as unified-diff headers!).
        let mut wo_sql = sample_wo(
            "wo_r47_sql",
            "codex",
            "qwen4-test",
            "succeeded",
            10_000,
            500,
            vec!["sql/query.sql"],
        );
        wo_sql.repo_path = repo.to_string_lossy().to_string();
        wo_sql.created_at = (Utc::now() - ChronoDuration::seconds(5)).to_rfc3339();
        wo_sql.finished_at = Some((Utc::now() - ChronoDuration::seconds(2)).to_rfc3339());
        db.insert_work_order(&wo_sql).unwrap();
        record_work_order_outcome(&db, &cfg, &wo_sql);
        let sql_patch = "*** Begin Patch\n*** Update File: sql/query.sql\n@@\n--- comment 1\n--- comment 2\n--- comment 3\n--- comment 4\n*** End Patch\n";
        let sql_insp = crate::hooks::parse_tool_inspection(
            &crate::hooks::HookProvider::Codex,
            &serde_json::json!({
                "cwd": repo.to_string_lossy().to_string(),
                "tool_name": "apply_patch",
                "tool_input": { "patch": sql_patch }
            }),
        );
        assert_eq!(sql_insp.changed_lines, 4);
        assert_eq!(sql_insp.target_file_edits.len(), 1);
        assert_eq!(sql_insp.target_file_edits[0].changed_lines, 4);
        assert_eq!(
            record_possible_rework_in_repo_with_edits(
                &db,
                &cfg,
                "codex",
                Some(&repo),
                &sql_insp.target_file_edits,
                &sql_insp.target_paths,
                sql_insp.changed_lines,
            ),
            1,
            "Codex R47 P2 #8: structured patch removing 4 `--` SQL comment lines MUST count as 4 changed lines!"
        );
        let trj_sql = db.get_adaptive_trajectory_by_wo("wo_r47_sql").unwrap().unwrap();
        assert!(trj_sql.rework_detected);
        assert!(trj_sql.rework_reason.as_deref().unwrap_or("").contains("(4 linhas)"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
