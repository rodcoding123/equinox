use crate::config::{ActiveEconomyConfig, EquinoxConfig};
use crate::db::{AgentMessage, Db, NewMemory};
use crate::llm::LocalEngineManager;
use chrono::{Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{RwLock, broadcast};
use uuid::Uuid;

const MAX_SHADOW_HISTORY: usize = 12;
const MAX_DIFF_CHARS: usize = 5400;
const MAX_STAGE_SNIPPET_CHARS: usize = 4400;

fn default_shadow_kind() -> String {
    "shadow_review".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveWorkOffer {
    pub provider: String,
    pub provider_label: String,
    pub project: String,
    pub repo_path: Option<String>,
    pub dirty_files: usize,
    pub gpu_model: String,
    pub vram_free_gb: f32,
    pub gpu_idle_mins: u64,
    pub level_code: String,
    pub whisper_pt: String,
    pub created_at: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShadowReviewItem {
    pub id: String,
    #[serde(default = "default_shadow_kind")]
    pub kind: String,
    #[serde(default)]
    pub kind_label_pt: String,
    #[serde(default)]
    pub target_file: Option<String>,
    pub provider: String,
    pub project: String,
    pub repo_path: String,
    pub diff_hash: String,
    pub model: String,
    pub summary_pt: String,
    pub findings_md: String,
    pub tokens_saved: i64,
    pub duration_ms: u64,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveEconomyStatus {
    pub enabled: bool,
    pub shadow_copilot_enabled: bool,
    pub running_shadow: bool,
    pub current_action_pt: Option<String>,
    pub gpu_idle_mins: u64,
    #[serde(default)]
    pub active_ai_sessions: usize,
    #[serde(default)]
    pub gpu_busy: bool,
    #[serde(default)]
    pub recruitment_status: String,
    #[serde(default)]
    pub recruitment_note_pt: String,
    #[serde(default)]
    pub recruitment_note_en: String,
    pub active_offers: Vec<ActiveWorkOffer>,
    pub recent_shadows: Vec<ShadowReviewItem>,
    pub total_offers_sent: u64,
    pub total_shadow_runs: u64,
    pub total_tokens_saved: i64,
    pub last_patrol_at: Option<String>,
    pub last_solicitation_pt: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateActiveEconomyReq {
    pub enabled: Option<bool>,
    pub shadow_copilot_enabled: Option<bool>,
    pub idle_trigger_mins: Option<u64>,
    pub solicitation_cooldown_mins: Option<u64>,
    pub shadow_cooldown_mins: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TriggerActiveEconomyReq {
    #[serde(default = "default_true")]
    pub run_shadow: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Default)]
struct ActiveEconomyInner {
    running_shadow: bool,
    current_action_pt: Option<String>,
    gpu_idle_mins: u64,
    active_ai_sessions: usize,
    active_offers: HashMap<String, ActiveWorkOffer>,
    last_offer_sent_at: HashMap<String, Instant>,
    last_shadow_by_key: HashMap<(String, String), (String, Instant)>, // (repo, stage_kind) -> (content_hash, when)
    completed_shadow_hashes: std::collections::HashSet<String>, // bounded per-file dedupe across cycles
    recent_shadows: VecDeque<ShadowReviewItem>,
    total_offers_sent: u64,
    total_shadow_runs: u64,
    total_tokens_saved: i64,
    last_patrol_at: Option<String>,
    last_solicitation_pt: Option<String>,
}

fn state() -> &'static Mutex<ActiveEconomyInner> {
    static S: OnceLock<Mutex<ActiveEconomyInner>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(ActiveEconomyInner::default()))
}

fn compute_recruitment_health(
    gpu_busy: bool,
    active_ai_sessions: usize,
    gpu_idle_mins: u64,
) -> (&'static str, String, String) {
    if gpu_busy {
        (
            "working",
            "GPU ativa processando tarefa local.".to_string(),
            "Local GPU actively executing work.".to_string(),
        )
    } else if active_ai_sessions > 0 && gpu_idle_mins >= 5 {
        (
            "underutilized",
            format!("GPU ociosa há {gpu_idle_mins}m enquanto {active_ai_sessions} IA(s) codam — recrutando fatias."),
            format!("GPU idle {gpu_idle_mins}m while {active_ai_sessions} AI(s) code — recruiting slices."),
        )
    } else if active_ai_sessions > 0 {
        (
            "recruiting",
            format!("GPU pronta recrutando trabalho de {active_ai_sessions} IA(s) ativa(s)."),
            format!("GPU ready and recruiting slices from {active_ai_sessions} active AI(s)."),
        )
    } else {
        (
            "idle",
            "Sem IAs de código ativas no momento.".to_string(),
            "No coding AIs active right now.".to_string(),
        )
    }
}

fn pick_offload_hint_files(
    repo_path: Option<&str>,
    dirty_preview: &[String],
    max_lines: usize,
) -> Vec<String> {
    let Some(repo) = repo_path.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let root = Path::new(repo);
    if !root.is_dir() {
        return Vec::new();
    }
    let mut scored: Vec<(u8, String)> = Vec::new();
    for rel in dirty_preview.iter().take(12) {
        let p = root.join(rel);
        let Ok(meta) = std::fs::metadata(&p) else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > 40_000 {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&p) else {
            continue;
        };
        if text.lines().count() > max_lines {
            continue;
        }
        let lower = rel.to_ascii_lowercase();
        let score = if lower.contains("test")
            || lower.ends_with(".json")
            || lower.ends_with(".toml")
            || lower.contains("i18n")
            || lower.contains("mock")
            || lower.contains("helper")
        {
            0
        } else {
            1
        };
        scored.push((score, rel.replace('\\', "/")));
    }
    scored.sort_by_key(|(s, _)| *s);
    scored.into_iter().take(2).map(|(_, f)| f).collect()
}

pub fn get_status(cfg: &EquinoxConfig) -> ActiveEconomyStatus {
    let g = state().lock().unwrap();
    let now = Utc::now();
    let mut offers: Vec<ActiveWorkOffer> = g
        .active_offers
        .values()
        .filter(|o| {
            chrono::DateTime::parse_from_rfc3339(&o.expires_at)
                .map(|dt| dt.with_timezone(&Utc) > now)
                .unwrap_or(false)
        })
        .cloned()
        .collect();
    offers.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    let gpu_busy = !crate::worker::queue_is_empty() || g.running_shadow;
    let active_ai_sessions = g.active_ai_sessions;
    let (rec_status, rec_pt, rec_en) =
        compute_recruitment_health(gpu_busy, active_ai_sessions, g.gpu_idle_mins);

    ActiveEconomyStatus {
        enabled: cfg.active_economy.enabled,
        shadow_copilot_enabled: cfg.active_economy.shadow_copilot_enabled,
        running_shadow: g.running_shadow,
        current_action_pt: g.current_action_pt.clone(),
        gpu_idle_mins: g.gpu_idle_mins,
        active_ai_sessions,
        gpu_busy,
        recruitment_status: rec_status.to_string(),
        recruitment_note_pt: rec_pt,
        recruitment_note_en: rec_en,
        active_offers: offers,
        recent_shadows: g.recent_shadows.iter().cloned().collect(),
        total_offers_sent: g.total_offers_sent,
        total_shadow_runs: g.total_shadow_runs,
        total_tokens_saved: g.total_tokens_saved,
        last_patrol_at: g.last_patrol_at.clone(),
        last_solicitation_pt: g.last_solicitation_pt.clone(),
    }
}

pub fn update_config(
    cfg: &mut EquinoxConfig,
    req: UpdateActiveEconomyReq,
) -> Result<ActiveEconomyConfig, String> {
    let updated = cfg
        .mutate_locked(|c| {
            if let Some(en) = req.enabled {
                c.active_economy.enabled = en;
            }
            if let Some(sh) = req.shadow_copilot_enabled {
                c.active_economy.shadow_copilot_enabled = sh;
            }
            if let Some(idle) = req.idle_trigger_mins {
                c.active_economy.idle_trigger_mins = idle.clamp(1, 30);
            }
            if let Some(cd) = req.solicitation_cooldown_mins {
                c.active_economy.solicitation_cooldown_mins = cd.clamp(2, 60);
            }
            if let Some(scd) = req.shadow_cooldown_mins {
                c.active_economy.shadow_cooldown_mins = scd.clamp(3, 60);
            }
            Ok(c.active_economy.clone())
        })
        .map_err(|e| format!("Failed saving active economy config: {e}"))?;
    if !updated.enabled {
        clear_offers_disk_file();
    }
    Ok(updated)
}

fn offers_disk_path() -> std::path::PathBuf {
    EquinoxConfig::home_dir().join("active_offers.json")
}

fn whisper_marker_path(provider_id: &str) -> std::path::PathBuf {
    EquinoxConfig::home_dir().join(format!("whisper_ts_{provider_id}.txt"))
}

fn persist_offers_to_disk(offers: &[ActiveWorkOffer]) {
    if cfg!(test) {
        return;
    }
    if let Ok(txt) = serde_json::to_string(offers) {
        let _ = std::fs::write(offers_disk_path(), txt);
    }
}

fn clear_offers_disk_file() {
    if cfg!(test) {
        return;
    }
    let _ = std::fs::remove_file(offers_disk_path());
}

/// Fast (<0.2ms) non-blocking hook whisper reader called by `equinox hook` during active
/// Claude Code / Codex turns. Rate-limited strictly by `solicitation_cooldown_mins` per provider
/// so it gently offers idle local GPU capacity without ever spamming or blocking edits!
pub fn pop_hook_whisper_for_provider(cfg: &EquinoxConfig, provider_id: &str) -> Option<String> {
    if !cfg.active_economy.enabled || cfg!(test) {
        return None;
    }
    let raw = std::fs::read_to_string(offers_disk_path()).ok()?;
    let offers: Vec<ActiveWorkOffer> = serde_json::from_str(&raw).ok()?;
    let now = Utc::now();
    let offer = offers.into_iter().find(|o| {
        o.provider.eq_ignore_ascii_case(provider_id)
            && chrono::DateTime::parse_from_rfc3339(&o.expires_at)
                .map(|dt| dt.with_timezone(&Utc) > now)
                .unwrap_or(false)
    })?;

    // Strict per-provider cooldown file so multiple tool calls in a burst never repeat the whisper
    let cd_secs = (cfg.active_economy.solicitation_cooldown_mins.max(2) * 60) as i64;
    let marker = whisper_marker_path(provider_id);
    if let Ok(prev_ts) = std::fs::read_to_string(&marker) {
        if let Ok(prev_epoch) = prev_ts.trim().parse::<i64>() {
            if now.timestamp() - prev_epoch < cd_secs {
                return None;
            }
        }
    }
    let _ = std::fs::write(&marker, now.timestamp().to_string());
    Some(offer.whisper_pt)
}

fn fnv1a_hex(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn compute_gpu_idle_mins(db: &Db) -> u64 {
    let now = Utc::now();
    let last_wo = db
        .list_work_orders(6)
        .ok()
        .and_then(|list| {
            list.into_iter()
                .find(|w| w.assigned_engine == "local")
                .and_then(|w| w.finished_at.or(Some(w.created_at)))
        })
        .and_then(|ts| chrono::DateTime::parse_from_rfc3339(&ts).ok())
        .map(|dt| (now - dt.with_timezone(&Utc)).num_minutes().max(0) as u64);

    let last_shadow = state()
        .lock()
        .ok()
        .and_then(|g| g.recent_shadows.front().map(|s| s.created_at.clone()))
        .and_then(|ts| chrono::DateTime::parse_from_rfc3339(&ts).ok())
        .map(|dt| (now - dt.with_timezone(&Utc)).num_minutes().max(0) as u64);

    match (last_wo, last_shadow) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => 30,
    }
}

/// Resolves a human-friendly display label for Economia Ativa whispers/subjects
/// so raw Hugging Face URIs (`hf:owner/repo/shard.gguf`) never leak into agent prompts.
pub fn format_offer_model_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(lbl) = crate::config::resolve_magnitude_model_label(trimmed) {
        return lbl;
    }
    if let Some(rest) = trimmed.strip_prefix("hf:") {
        let mut parts = rest.split('/');
        let _owner = parts.next();
        if let Some(repo) = parts.next() {
            let clean = repo
                .trim_end_matches("-GGUF")
                .trim_end_matches("-gguf")
                .replace("-GSQ-RCO", "");
            if !clean.is_empty() {
                return clean.replacen('-', " ", 1);
            }
        }
    }
    trimmed.to_string()
}

fn provider_label(p: &str) -> &'static str {
    match p {
        "claude" => "Claude",
        "codex" => "Codex",
        _ => "Antigravity",
    }
}

/// Spawns the lightweight background Economia Ativa patrol loop (runs every 40s, zero CPU bloat).
pub fn spawn_active_economy_loop(
    db: Db,
    cfg_lock: Arc<RwLock<EquinoxConfig>>,
    engine: LocalEngineManager,
    tx: broadcast::Sender<String>,
) {
    tokio::spawn(async move {
        // Give initial boot prewarmer a few seconds before first patrol
        tokio::time::sleep(Duration::from_secs(18)).await;
        loop {
            let cfg = cfg_lock.read().await.clone();
            if cfg.active_economy.enabled {
                let _ = run_patrol_once(&db, &cfg, &engine, &tx, false, cfg.active_economy.shadow_copilot_enabled).await;
            }
            tokio::time::sleep(Duration::from_secs(40)).await;
        }
    });
}

use std::sync::Arc;

/// Runs one Economia Ativa cycle:
/// 1) Checks if local GPU is idle & within VRAM-aware resource budget while frontier AIs are working.
/// 2) Proactively sends non-blocking work solicitations (hook whispers + deduplicated inbox messages).
/// 3) Optionally runs a fast, read-only Local GPU Shadow Pre-Review & Test Blueprint on active dirty `git diff`.
pub async fn run_patrol_once(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    force_manual: bool,
    allow_shadow: bool,
) -> ActiveEconomyStatus {
    let now = Utc::now();
    {
        if let Ok(mut g) = state().lock() {
            g.last_patrol_at = Some(now.to_rfc3339());
        }
    }

    if !force_manual && !cfg.active_economy.enabled {
        return get_status(cfg);
    }

    // Never collide with an active local job, Arena benchmark, or an already running Shadow pass
    if !crate::worker::queue_is_empty() || crate::arena::get_progress().running {
        return get_status(cfg);
    }
    let already_shadowing = state().lock().map(|g| g.running_shadow).unwrap_or(false);
    if already_shadowing {
        return get_status(cfg);
    }

    // Check local engine readiness + VRAM-aware resource budget
    let eng_st = engine.status(&cfg.local_engine).await;
    if eng_st.status != "ready" && eng_st.managed_pid.is_none() {
        return get_status(cfg);
    }
    let env = crate::adaptive::sample_envelope(cfg, false);
    // Do NOT abort work-offer recruitment on transient CPU spikes when GPU/VRAM/RAM are healthy!
    let gpu_ram_ready = env.ram_free_gb >= cfg.resource_budget.min_free_ram_gb
        && env.vram_used_pct.map(|v| v <= cfg.resource_budget.max_vram_pct).unwrap_or(true)
        && env.gpu_util_pct.map(|u| u <= cfg.resource_budget.max_gpu_util_pct).unwrap_or(true);
    if !force_manual && !gpu_ram_ready {
        return get_status(cfg);
    }

    let idle_mins = compute_gpu_idle_mins(db);
    {
        if let Ok(mut g) = state().lock() {
            g.gpu_idle_mins = idle_mins;
        }
    }
    if !force_manual && idle_mins < cfg.active_economy.idle_trigger_mins {
        return get_status(cfg);
    }

    // Read active frontier sessions (prefer warm Agora cache; build fresh on manual trigger)
    let agora_snap: crate::agora::AgoraSnapshot = if !force_manual {
        if let Some(hit) = crate::warm_cache::get("agora") {
            serde_json::from_value(hit.value).unwrap_or_else(|_| crate::agora::build_agora_snapshot(db, cfg))
        } else {
            return get_status(cfg);
        }
    } else {
        let db_c = db.clone();
        let cfg_c = cfg.clone();
        tokio::task::spawn_blocking(move || crate::agora::build_agora_snapshot(&db_c, &cfg_c))
            .await
            .unwrap_or_else(|_| crate::agora::build_agora_snapshot(db, cfg))
    };

    // Collect currently working / attention sessions per provider
    struct ActiveTarget {
        provider: String,
        project: String,
        repo_path: Option<String>,
        dirty_files: usize,
    }
    let mut active_by_provider: HashMap<String, ActiveTarget> = HashMap::new();
    let mut total_active_sessions: usize = 0;
    for proj in &agora_snap.projects {
        for s in &proj.sessions {
            if s.state != "working" && s.state != "needs_attention" {
                continue;
            }
            total_active_sessions += 1;
            let pkey = crate::adaptive::normalize_provider(&s.provider).to_string();
            let cand_repo = s.repo_path.clone().or_else(|| proj.repo_path.clone());
            let cand_dirty = s.dirty_files_count.max(proj.dirty_files_count);
            let replace = match active_by_provider.get(&pkey) {
                None => true,
                Some(prev) => prev.repo_path.is_none() && cand_repo.is_some(),
            };
            if replace {
                active_by_provider.insert(
                    pkey.clone(),
                    ActiveTarget {
                        provider: pkey,
                        project: proj.project.clone(),
                        repo_path: cand_repo,
                        dirty_files: cand_dirty,
                    },
                );
            }
        }
    }

    if let Ok(mut g) = state().lock() {
        g.active_ai_sessions = total_active_sessions;
    }
    if active_by_provider.is_empty() {
        return get_status(cfg);
    }

    // M-07: Work solicitations advertise the coding model (`coder_model_name`), while Shadow Copilot
    // reviews run on the fast primary lane and attribute each review to the ACTUAL `resp.model` returned!
    // Never advertise an offline Magnitude model: kick off non-blocking recovery and fall back to
    // a ready Ollama coding model (using THAT fallback model's own adaptive profile & allowance).
    let coder_cfg = cfg.local_engine.for_coder_role();
    let mut effective_cfg = cfg.clone();
    let mut using_fallback_model = false;
    let model_name = if crate::config::LocalEngineConfig::is_magnitude_endpoint(&coder_cfg.endpoint)
        && !engine.is_magnitude_endpoint_ready(&coder_cfg.endpoint).await
    {
        if !cfg.local_engine.disable_bundled_magnitude
            && LocalEngineManager::find_magnitude_bin().is_some()
            && LocalEngineManager::is_default_magnitude_origin(&coder_cfg.endpoint)
        {
            let eng_rec = engine.clone();
            tokio::spawn(async move {
                if eng_rec.is_default_magnitude_confirmed_offline().await {
                    let _ = eng_rec.try_start_magnitude().await;
                }
            });
        }
        let primary_ep = EquinoxConfig::normalize_local_endpoint(
            &cfg.local_engine.endpoint,
            &cfg.local_engine.mode,
        );
        let fallback_model = if LocalEngineManager::is_loopback_endpoint(&primary_ep)
            && !crate::config::LocalEngineConfig::is_magnitude_endpoint(&primary_ep)
        {
            if let Some(ollama_base) =
                crate::config::LocalEngineConfig::ollama_native_api_base_from_endpoint(&primary_ep)
            {
                match crate::setup::detect_ollama_models_probe(&ollama_base).await {
                    crate::setup::OllamaTagsProbe::Ready(models) => {
                        crate::worker::rank_ollama_coder_fallbacks(&models)
                            .into_iter()
                            .next()
                    }
                    _ => None,
                }
            } else {
                None
            }
        } else {
            None
        };
        match fallback_model {
            Some(m) => {
                using_fallback_model = true;
                effective_cfg.local_engine.coder_model = Some(m.clone());
                effective_cfg.local_engine.coder_backend = Some("ollama".to_string());
                effective_cfg.local_engine.coder_endpoint = None;
                m
            }
            None => return get_status(cfg),
        }
    } else {
        let coder_name = cfg.local_engine.coder_model_name();
        if !coder_name.is_empty() {
            coder_name.to_string()
        } else if !eng_st.active_model.trim().is_empty() {
            eng_st.active_model.clone()
        } else {
            cfg.local_engine.model.clone()
        }
    };
    let display_model = format_offer_model_label(&model_name);
    let vram_free_gb = env
        .vram_total_gb
        .zip(env.vram_used_gb)
        .map(|(t, u)| ((t - u).max(0.0) * 10.0).round() / 10.0)
        .unwrap_or(0.0);

    // 1. PROACTIVE WORK SOLICITATION ("Pedir Trabalho" -> non-blocking hook whispers + deduplicated inbox)
    let solicit_cd = Duration::from_secs(cfg.active_economy.solicitation_cooldown_mins.max(2) * 60);
    let mut solicited_labels: Vec<String> = Vec::new();
    let mut disk_offers: Vec<ActiveWorkOffer> = Vec::new();

    for target in active_by_provider.values() {
        if !using_fallback_model {
            let _ = crate::adaptive::maybe_open_idle_recovery_probe(
                db,
                &effective_cfg,
                &target.provider,
                idle_mins,
            );
        }
        let allow = crate::adaptive::effective_allowance_for(db, &effective_cfg, &target.provider);
        let plbl = provider_label(&target.provider);
        let dirty_hint = if target.dirty_files > 0 {
            format!(" ({} arq. modificados)", target.dirty_files)
        } else {
            String::new()
        };
        let idle_str = if idle_mins >= 60 {
            format!("{}h", idle_mins / 60)
        } else {
            format!("{idle_mins}m")
        };
        let candidate_files = if target.dirty_files > 0 {
            let dirty_paths = target
                .repo_path
                .as_deref()
                .map(collect_dirty_offload_paths)
                .unwrap_or_default();
            pick_offload_hint_files(
                target.repo_path.as_deref(),
                &dirty_paths,
                allow.spec.max_file_lines,
            )
        } else {
            Vec::new()
        };
        let file_hint_suffix = if candidate_files.is_empty() {
            String::new()
        } else {
            format!(
                " Ex.: delegue testes/ajustes em {} via `equinox_offload_task(wait=true)`.",
                candidate_files
                    .iter()
                    .map(|f| format!("`{f}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let header = if idle_mins >= 5 {
            format!("[Equinox Economia Ativa — GPU Parada há {idle_str}!]")
        } else {
            "[Equinox Economia Ativa — GPU Livre]".to_string()
        };

        let whisper_pt = format!(
            "{header} Sua GPU local (`{display_model}`, {vram_free_gb:.1} GB VRAM livre, fila 0 há {idle_str}) está pedindo trabalho enquanto você atua em `{}`{dirty_hint}. Perfil **{}** liberado (até {} arq / ≤{} linhas): delegue 1 fatia agora via `equinox_offload_task(wait=true)` (testes unitários, mocks, i18n, helpers ou refactor focado) ou use `equinox_compress_context` em arquivos grandes para poupar sua cota semanal!{file_hint_suffix}",
            target.project,
            allow.spec.code,
            allow.spec.max_files,
            allow.spec.max_file_lines
        );

        let offer = ActiveWorkOffer {
            provider: target.provider.clone(),
            provider_label: plbl.to_string(),
            project: target.project.clone(),
            repo_path: target.repo_path.clone(),
            dirty_files: target.dirty_files,
            gpu_model: display_model.clone(),
            vram_free_gb,
            gpu_idle_mins: idle_mins,
            level_code: allow.spec.code.clone(),
            whisper_pt: whisper_pt.clone(),
            created_at: now.to_rfc3339(),
            expires_at: (now + ChronoDuration::minutes(12)).to_rfc3339(),
        };

        let should_notify = {
            let g = state().lock().unwrap();
            force_manual
                || g.last_offer_sent_at
                    .get(&target.provider)
                    .map(|t| t.elapsed() >= solicit_cd)
                    .unwrap_or(true)
        };

        disk_offers.push(offer.clone());
        {
            let mut g = state().lock().unwrap();
            g.active_offers.insert(target.provider.clone(), offer);
            if should_notify {
                g.last_offer_sent_at.insert(target.provider.clone(), Instant::now());
                g.total_offers_sent += 1;
                solicited_labels.push(plbl.to_string());
            }
        }

        if should_notify {
            // Avoid flooding agent_messages: only send if no unread local_gpu solicitation for this provider
            let has_unread = db
                .list_agent_messages(Some(&target.provider), true, 15)
                .map(|msgs| {
                    msgs.iter()
                        .any(|m| m.from_provider == "local_gpu" && m.subject.contains("GPU Local livre"))
                })
                .unwrap_or(false);
            if !has_unread {
                let msg_id = format!("msg_{}", &Uuid::new_v4().simple().to_string()[..12]);
                let _ = db.insert_agent_message(&AgentMessage {
                    id: msg_id.clone(),
                    from_provider: "local_gpu".into(),
                    to_provider: target.provider.clone(),
                    project: target.project.clone(),
                    subject: format!("GPU Local livre ({display_model}) pedindo 1 fatia {}", allow.spec.code),
                    body: whisper_pt.clone(),
                    thread_id: msg_id,
                    kind: crate::db::AgentMessageKind::Note,
                    session_outcome: None,
                    status: "unread".into(),
                    created_at: Utc::now().to_rfc3339(),
                });
            }
        }
    }

    if !disk_offers.is_empty() {
        persist_offers_to_disk(&disk_offers);
        if force_manual {
            for offer in &disk_offers {
                let _ = std::fs::remove_file(whisper_marker_path(&offer.provider));
            }
        }
    }

    if !solicited_labels.is_empty() {
        solicited_labels.sort();
        let line = format!("Pediu trabalho p/ {} ({})", solicited_labels.join(", "), display_model);
        {
            let mut g = state().lock().unwrap();
            g.last_solicitation_pt = Some(line.clone());
        }
        let _ = db.log_event(
            "active_economy",
            "local",
            &line,
            &format!("GPU ociosa com {vram_free_gb:.1} GB VRAM livre enquanto {} IA(s) trabalham.", solicited_labels.len()),
            0,
            0,
        );
        let _ = tx.send(json!({"type": "active_economy_updated", "action": "solicited", "targets": solicited_labels}).to_string());
    }

    // 2. AUTONOMOUS 3-STAGE READ-ONLY SHADOW COPILOT PIPELINE:
    //    Stage 1: `shadow_review` (git diff pre-review)
    //    Stage 2: `shadow_test_draft` (copy-ready unit test blueprint for untested modified source files)
    //    Stage 3: `shadow_digest` (surgical ~250-tok symbol dossier for modified >420-line files)
    // Runs AT MOST 1 stage across distinct dirty repos per patrol cycle (zero git mutation, $0 GPU).
    if allow_shadow && (force_manual || env.within_budget) {
        if !force_manual && engine.is_magnitude_warm(1200).await {
            tracing::info!(
                "Shadow Copilot paused: preserving warm Magnitude coder model in VRAM (20m window)"
            );
            return get_status(cfg);
        }
        let mut candidates: Vec<&ActiveTarget> = active_by_provider
            .values()
            .filter(|t| t.repo_path.as_deref().map(|r| Path::new(r).is_dir()).unwrap_or(false))
            .collect();
        candidates.sort_by(|a, b| b.dirty_files.cmp(&a.dirty_files));

        let mut seen_repos: std::collections::HashSet<String> = std::collections::HashSet::new();
        for cand in candidates {
            let Some(ref repo_path) = cand.repo_path else {
                continue;
            };
            let norm_repo = normalize_repo_key(repo_path);
            if !seen_repos.insert(norm_repo) {
                continue;
            }
            if run_next_shadow_stage_for_repo(
                db,
                cfg,
                engine,
                tx,
                &cand.provider,
                &cand.project,
                repo_path,
                &model_name,
                force_manual,
            )
            .await
            {
                break;
            }
        }
    }

    get_status(cfg)
}

#[derive(Debug, Clone)]
struct PlannedShadowStage {
    kind: &'static str,
    kind_label_pt: &'static str,
    target_file: Option<String>,
    content_hash: String,
    action_pt: String,
    system_prompt: &'static str,
    user_prompt: String,
    max_tokens: u32,
    est_tokens_saved: i64,
    memory_title: String,
    inbox_subject: String,
}

fn normalize_repo_key(repo_path: &str) -> String {
    repo_path
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

fn stage_already_fresh(repo_path: &str, stage_kind: &str, content_hash: &str, cd: Duration) -> bool {
    let key = (normalize_repo_key(repo_path), stage_kind.to_string());
    let g = state().lock().unwrap();
    if let Some((prev_hash, when)) = g.last_shadow_by_key.get(&key) {
        prev_hash == content_hash || when.elapsed() < cd
    } else {
        false
    }
}

fn stage_exact_hash_done(repo_path: &str, stage_kind: &str, content_hash: &str) -> bool {
    let norm = normalize_repo_key(repo_path);
    let key = (norm.clone(), stage_kind.to_string());
    let flat_key = format!("{norm}|{stage_kind}|{content_hash}");
    let g = state().lock().unwrap();
    g.completed_shadow_hashes.contains(&flat_key)
        || g.last_shadow_by_key
            .get(&key)
            .map(|(h, _)| h == content_hash)
            .unwrap_or(false)
}

/// Maps a source file path to its exact (language, mandatory test framework, code fence)
/// so small local models NEVER mix languages/frameworks (e.g. Python/Vitest on `.gd` Godot scripts).
pub fn detect_lang_and_test_framework(rel_path: &str) -> (&'static str, &'static str, &'static str) {
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "gd" => (
            "GDScript (Godot 4)",
            "script headless `extends SceneTree` com `assert(...)` e `quit(0)` — PROIBIDO Python, Vitest ou Jest",
            "gdscript",
        ),
        "rs" => (
            "Rust",
            "`#[cfg(test)] mod tests` com `#[test]` e `assert_eq!` — PROIBIDO JS/Python",
            "rust",
        ),
        "ts" | "tsx" => (
            "TypeScript",
            "Vitest (`import { describe, it, expect } from 'vitest'`)",
            "ts",
        ),
        "js" | "jsx" | "mjs" | "cjs" => (
            "JavaScript",
            "Vitest ou `node:test` (`import test from 'node:test'; import assert from 'node:assert/strict'`)",
            "js",
        ),
        "py" => ("Python", "pytest (`def test_...(): assert ...`)", "python"),
        "go" => ("Go", "`testing` (`func TestXxx(t *testing.T)`)", "go"),
        "php" => ("PHP", "PHPUnit (`public function test...(): void`)", "php"),
        "vue" | "svelte" => (
            "TypeScript / Component",
            "Vitest (`import { describe, it, expect } from 'vitest'`)",
            "ts",
        ),
        _ => ("código fonte", "testes unitários idiomáticos da linguagem do arquivo", "text"),
    }
}

/// Strips binary diff notices (`Binary files ... differ`) and non-code asset hunks
/// so Shadow Copilot never wastes GPU cycles reviewing `.ogg`/`.png`/`.exe` binaries.
pub fn strip_binary_diff_lines(diff: &str) -> String {
    let mut out = Vec::new();
    let mut skip_section = false;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            let low = line.to_ascii_lowercase();
            skip_section = [
                ".ogg", ".wav", ".mp3", ".png", ".jpg", ".jpeg", ".webp", ".mp4", ".mov",
                ".exe", ".dll", ".pck", ".so", ".dylib", ".ttf", ".otf", ".woff", ".woff2",
                ".import", ".lock", "package-lock.json", "cargo.lock", "/.qa/",
            ]
            .iter()
            .any(|ext| low.contains(ext));
            if !skip_section {
                out.push(line);
            }
            continue;
        }
        if skip_section {
            continue;
        }
        let t = line.trim_start();
        if t.starts_with("Binary files ") || t.starts_with("GIT binary patch") {
            continue;
        }
        out.push(line);
    }
    out.join("\n").trim().to_string()
}

/// Picks the next uncompleted read-only Shadow Copilot stage for `repo_path` and executes it on the idle local GPU.
/// Returns `true` if a stage actually ran on the GPU.
async fn run_next_shadow_stage_for_repo(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    provider: &str,
    project: &str,
    repo_path: &str,
    model_name: &str,
    force_manual: bool,
) -> bool {
    // Atomic claim BEFORE git/disk work so two overlapping triggers never execute concurrently
    {
        let mut g = state().lock().unwrap();
        if g.running_shadow {
            return false;
        }
        g.running_shadow = true;
    }

    let shadow_cd = Duration::from_secs(cfg.active_economy.shadow_cooldown_mins.max(3) * 60);
    let repo_owned = repo_path.to_string();
    let project_owned = project.to_string();
    let provider_lbl = provider_label(provider).to_string();
    // C2-M05: Plan shadow review using the actual fast-lane model (NOT the coder lane model)
    // and finalize the persistent memory title from `resp.model` after inference completes!
    let fast_model_hint = if !cfg.local_engine.model.trim().is_empty() {
        cfg.local_engine.model.trim().to_string()
    } else {
        model_name.to_string()
    };
    let model_owned = fast_model_hint.clone();

    let planned = tokio::task::spawn_blocking(move || {
        plan_shadow_stage(
            &repo_owned,
            &project_owned,
            &provider_lbl,
            &model_owned,
            shadow_cd,
            force_manual,
        )
    })
    .await
    .ok()
    .flatten();

    let Some(stage) = planned else {
        if let Ok(mut g) = state().lock() {
            g.running_shadow = false;
            g.current_action_pt = None;
        }
        return false;
    };

    // Update live action description (pulses the Fluxo topology cable live!)
    {
        let mut g = state().lock().unwrap();
        g.current_action_pt = Some(stage.action_pt.clone());
    }
    let _ = tx.send(
        json!({
            "type": "active_economy_updated",
            "action": "shadow_started",
            "stage": stage.kind,
            "project": project,
            "provider": provider
        })
        .to_string(),
    );

    let t0 = Instant::now();
    let messages = vec![
        json!({
            "role": "system",
            "content": stage.system_prompt
        }),
        json!({
            "role": "user",
            "content": stage.user_prompt
        }),
    ];

    // F-H01: Autonomous Shadow Copilot reads private git diffs & source code in the background —
    // MUST enforce strict loopback-only execution so private repo material NEVER leaves the machine!
    let chat_res = engine
        .chat_loopback_only(&cfg.local_engine, &messages, None, 0.15, stage.max_tokens)
        .await;
    let duration_ms = t0.elapsed().as_millis() as u64;

    match chat_res {
        Ok(resp) if !resp.content.trim().is_empty() => {
            let findings = resp.content.trim().to_string();
            let first_line = findings
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("```"))
                .unwrap_or(stage.kind_label_pt)
                .chars()
                .take(120)
                .collect::<String>();
            let out_tokens = (findings.len() as i64 / 4).max(120);
            let tokens_saved = stage.est_tokens_saved.saturating_sub(out_tokens).max(450);

            let actual_shadow_model = if !resp.model.trim().is_empty() {
                resp.model.trim().to_string()
            } else {
                fast_model_hint.clone()
            };
            let resolved_memory_title = if stage.kind == "shadow_review" {
                format!("Shadow Pre-Review ({actual_shadow_model}): {project}")
            } else {
                stage.memory_title.clone()
            };

            let item = ShadowReviewItem {
                id: format!("shd_{}", &Uuid::new_v4().simple().to_string()[..10]),
                kind: stage.kind.to_string(),
                kind_label_pt: stage.kind_label_pt.to_string(),
                target_file: stage.target_file.clone(),
                provider: provider.to_string(),
                project: project.to_string(),
                repo_path: repo_path.to_string(),
                diff_hash: stage.content_hash.clone(),
                model: actual_shadow_model,
                summary_pt: first_line.clone(),
                findings_md: findings.clone(),
                tokens_saved,
                duration_ms,
                created_at: Utc::now().to_rfc3339(),
            };

            let _ = db.insert_memory(NewMemory {
                kind: stage.kind.to_string(),
                scope: project.to_string(),
                title: resolved_memory_title,
                content: findings.clone(),
                source_provider: "local_gpu".into(),
                tags: vec![
                    "shadow_copilot".into(),
                    "active_economy".into(),
                    stage.kind.into(),
                    provider.into(),
                ],
                pinned: false,
            });
            let shd_msg_id = format!("msg_{}", &Uuid::new_v4().simple().to_string()[..12]);
            let _ = db.insert_agent_message(&AgentMessage {
                id: shd_msg_id.clone(),
                from_provider: "local_gpu".into(),
                to_provider: provider.to_string(),
                project: project.to_string(),
                subject: stage.inbox_subject.clone(),
                body: findings.clone(),
                thread_id: shd_msg_id,
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: Utc::now().to_rfc3339(),
            });
            let target_suffix = stage
                .target_file
                .as_deref()
                .and_then(|f| Path::new(f).file_name().and_then(|s| s.to_str()))
                .map(|b| format!(" ({b})"))
                .unwrap_or_default();
            let _ = db.log_event(
                stage.kind,
                provider,
                &format!(
                    "{}: {project}{target_suffix} ({:.1}s)",
                    stage.kind_label_pt,
                    (duration_ms as f32 / 1000.0).max(0.1)
                ),
                &first_line,
                resp.prompt_tokens + resp.completion_tokens,
                tokens_saved,
            );

            if let Ok(mut g) = state().lock() {
                g.running_shadow = false;
                g.current_action_pt = None;
                g.gpu_idle_mins = 0;
                g.total_shadow_runs += 1;
                g.total_tokens_saved += tokens_saved;
                let norm_r = normalize_repo_key(repo_path);
                if g.completed_shadow_hashes.len() >= 128 {
                    g.completed_shadow_hashes.clear();
                }
                g.completed_shadow_hashes
                    .insert(format!("{norm_r}|{}|{}", stage.kind, stage.content_hash));
                g.last_shadow_by_key.insert(
                    (norm_r, stage.kind.to_string()),
                    (stage.content_hash, Instant::now()),
                );
                g.recent_shadows.push_front(item);
                while g.recent_shadows.len() > MAX_SHADOW_HISTORY {
                    g.recent_shadows.pop_back();
                }
            }
            crate::warm_cache::mark_stale_prefix("overview");
            crate::warm_cache::mark_stale_prefix("economics:");
            let _ = tx.send(
                json!({
                    "type": "active_economy_updated",
                    "action": "shadow_done",
                    "stage": stage.kind,
                    "project": project,
                    "provider": provider,
                    "tokens_saved": tokens_saved
                })
                .to_string(),
            );
            let _ = tx.send(json!({"type": "telemetry_updated", "kind": stage.kind}).to_string());
            true
        }
        _ => {
            if let Ok(mut g) = state().lock() {
                g.running_shadow = false;
                g.current_action_pt = None;
            }
            let _ = tx.send(json!({"type": "active_economy_updated", "action": "shadow_skipped"}).to_string());
            false
        }
    }
}

fn plan_shadow_stage(
    repo_path: &str,
    project: &str,
    provider_lbl: &str,
    model_name: &str,
    shadow_cd: Duration,
    force_manual: bool,
) -> Option<PlannedShadowStage> {
    let mut fallback_review: Option<PlannedShadowStage> = None;

    // Stage 1: Shadow Pre-Review on active git diff
    if let Some((stat_text, diff_text)) = collect_readonly_git_diff(repo_path) {
        let diff_hash = fnv1a_hex(&format!("{stat_text}\n{diff_text}"));
        let raw_tokens = ((stat_text.len() + diff_text.len()) as i64 / 4).max(600);
        let stage = PlannedShadowStage {
            kind: "shadow_review",
            kind_label_pt: "Shadow Pre-Review",
            target_file: None,
            content_hash: diff_hash.clone(),
            action_pt: format!("Shadow Copilot revisando diff de {project} para {provider_lbl}…"),
            system_prompt: "Você é o Equinox Shadow Copilot rodando localmente na GPU gratuita ($0) enquanto Claude/Codex/Gemini codam. Analise o git diff fornecido (somente leitura) e responda em português ultra-direto (máx. 220 palavras) com 3 blocos curtos:\n1. **Riscos / Edge Cases** (2–3 pontos concretos com nome de arquivo/função, só se houver risco real)\n2. **Testes Prontos p/ Offload Local** (1–2 sugestões cirúrgicas de testes unitários que podem ser delegadas via equinox_offload_task)\n3. **Resumo p/ IAs Paralelas** (2 bullets para outra IA entender rápido sem ler o diff inteiro).",
            user_prompt: format!("Projeto: {project} (ativo em {provider_lbl})\n\n=== GIT DIFF STAT ===\n{stat_text}\n\n=== GIT DIFF (TRECHO) ===\n{diff_text}"),
            max_tokens: 520,
            est_tokens_saved: raw_tokens + 1800,
            memory_title: format!("Shadow Pre-Review ({model_name}): {project}"),
            inbox_subject: format!("Shadow Pre-Review grátis ($0) em {project}"),
        };
        let done_same = stage_exact_hash_done(repo_path, "shadow_review", &diff_hash);
        if (!force_manual && !stage_already_fresh(repo_path, "shadow_review", &diff_hash, shadow_cd))
            || (force_manual && !done_same)
        {
            return Some(stage);
        }
        fallback_review = Some(stage);
    }

    // Collect dirty file list once for Stages 2 & 3
    let dirty_files = collect_dirty_code_paths(repo_path);

    // Stage 2: Autonomous Unit Test Blueprint for modified source files without companion test changes
    // Advances automatically to the NEXT untested file whose hash hasn't been audited yet!
    if let Some((rel_path, snippet, stage_hash)) =
        find_next_untested_modified_source(repo_path, &dirty_files)
    {
        let done_same = stage_exact_hash_done(repo_path, "shadow_test_draft", &stage_hash);
        if (!force_manual
            && !stage_already_fresh(repo_path, "shadow_test_draft", &stage_hash, shadow_cd))
            || (force_manual && !done_same)
        {
            let basename = Path::new(&rel_path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&rel_path);
            let (lang_name, framework_rule, code_fence) = detect_lang_and_test_framework(&rel_path);
            let raw_tokens = (snippet.len() as i64 / 4).max(500);
            return Some(PlannedShadowStage {
                kind: "shadow_test_draft",
                kind_label_pt: "Blueprint Testes",
                target_file: Some(rel_path.clone()),
                content_hash: stage_hash,
                action_pt: format!("Shadow Copilot criando blueprint de testes ({lang_name}) para {basename}…"),
                system_prompt: "Você é o Equinox Shadow Copilot (GPU local $0, somente leitura). Escreva um blueprint enxuto e pronto para uso de 2–3 testes unitários cirúrgicos cobrindo edge cases do arquivo modificado. RESPEITE ESTRITAMENTE a Linguagem e o Framework obrigatórios informados no prompt do usuário — NUNCA misture sintaxe de outra linguagem. Máximo 240 palavras + 1 bloco de código limpo pronto para colar ou delegar via `equinox_offload_task`.",
                user_prompt: format!(
                    "Projeto: {project} (ativo em {provider_lbl})\nArquivo modificado sem teste acompanhando: `{rel_path}`\nLinguagem OBRIGATÓRIA: **{lang_name}**\nFramework OBRIGATÓRIO: {framework_rule}\nBloco de código OBRIGATÓRIO: ```{code_fence}\n\n=== TRECHO / DIFF ===\n{snippet}"
                ),
                max_tokens: 580,
                est_tokens_saved: raw_tokens + 1700,
                memory_title: format!("Blueprint de Testes ({model_name}): {project} / {basename}"),
                inbox_subject: format!("Blueprint de testes grátis ($0) p/ {basename} em {project}"),
            });
        }
    }

    // Stage 3: Surgical Big-File Dossier for modified >420-line files (advances to next unaudited large file!)
    if let Some((rel_path, total_lines, file_bytes, digest_input, stage_hash)) =
        find_next_large_modified_source(repo_path, &dirty_files)
    {
        let done_same = stage_exact_hash_done(repo_path, "shadow_digest", &stage_hash);
        if (!force_manual
            && !stage_already_fresh(repo_path, "shadow_digest", &stage_hash, shadow_cd))
            || (force_manual && !done_same)
        {
            let basename = Path::new(&rel_path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&rel_path);
            let saved_est = ((file_bytes / 4) as i64).clamp(1400, 14_000);
            return Some(PlannedShadowStage {
                kind: "shadow_digest",
                kind_label_pt: "Dossiê Arquivo",
                target_file: Some(rel_path.clone()),
                content_hash: stage_hash,
                action_pt: format!("Shadow Copilot gerando dossiê de {basename} ({total_lines}L · {project})…"),
                system_prompt: "Você é o Equinox Shadow Copilot (GPU local $0). Gere um dossiê cirúrgico (máx. 180 palavras em português) sobre este arquivo grande para que Claude/Codex/Gemini entendam sua arquitetura sem precisar ler as centenas de linhas inteiras:\n1. **Símbolos & Responsabilidade** (funções/exports-chave)\n2. **Estado & Fluxo Crítico**\n3. **Armadilhas ao Editar**.",
                user_prompt: format!("Projeto: {project}\nArquivo grande modificado: `{rel_path}` ({total_lines} linhas)\n\n{digest_input}"),
                max_tokens: 400,
                est_tokens_saved: saved_est,
                memory_title: format!("Dossiê ({model_name}): {project} / {basename} ({total_lines}L)"),
                inbox_subject: format!("Dossiê cirúrgico grátis ($0) de {basename} ({total_lines}L)"),
            });
        }
    }

    if force_manual {
        return fallback_review;
    }
    None
}

fn is_shadow_code_file(rel: &str) -> bool {
    let norm = rel.replace('\\', "/").to_ascii_lowercase();
    if norm.starts_with(".codex/")
        || norm.starts_with(".claude/")
        || norm.starts_with(".gemini/")
        || norm.starts_with(".agents/")
        || norm.starts_with(".equinox/")
        || norm.contains("/node_modules/")
        || norm.contains("/dist/")
        || norm.contains("/target/")
    {
        return false;
    }
    let ext = Path::new(&norm)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    matches!(
        ext,
        "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "gd" | "py" | "go" | "php" | "vue" | "svelte"
    )
}

fn is_offload_hint_file(rel: &str) -> bool {
    if is_shadow_code_file(rel) {
        return true;
    }
    let norm = rel.replace('\\', "/").to_ascii_lowercase();
    if norm.starts_with(".codex/")
        || norm.starts_with(".claude/")
        || norm.starts_with(".gemini/")
        || norm.starts_with(".agents/")
        || norm.starts_with(".equinox/")
        || norm.contains("/node_modules/")
        || norm.contains("/dist/")
        || norm.contains("/target/")
    {
        return false;
    }
    let fname = Path::new(&norm)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if matches!(fname, "package-lock.json" | "yarn.lock" | "cargo.lock" | "pnpm-lock.yaml") {
        return false;
    }
    let ext = Path::new(&norm)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    matches!(ext, "json" | "toml")
}

fn collect_dirty_paths_with(repo_path: &str, filter: fn(&str) -> bool) -> Vec<String> {
    let Ok(out) = Command::new("git")
        .args(["-C", repo_path, "status", "--porcelain", "-uall"])
        .output()
    else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut paths = Vec::new();
    for line in text.lines() {
        if line.len() < 4 {
            continue;
        }
        let status = &line[..2];
        if status.contains('D') {
            continue;
        }
        let raw_path = line[3..].trim();
        let clean = raw_path
            .rsplit(" -> ")
            .next()
            .unwrap_or(raw_path)
            .trim_matches('"');
        if filter(clean) {
            paths.push(clean.to_string());
        }
    }
    paths
}

fn collect_dirty_code_paths(repo_path: &str) -> Vec<String> {
    collect_dirty_paths_with(repo_path, is_shadow_code_file)
}

fn collect_dirty_offload_paths(repo_path: &str) -> Vec<String> {
    collect_dirty_paths_with(repo_path, is_offload_hint_file)
}

fn pick_untested_sources_from_paths(dirty_paths: &[String]) -> Vec<String> {
    let test_stems: Vec<String> = dirty_paths
        .iter()
        .filter(|p| crate::hooks::is_test_file(p))
        .filter_map(|p| Path::new(p).file_stem().and_then(|s| s.to_str()))
        .map(|s| {
            s.to_ascii_lowercase()
                .replace(".test", "")
                .replace(".spec", "")
                .replace("_test", "")
        })
        .collect();

    let mut out = Vec::new();
    for p in dirty_paths {
        if crate::hooks::is_test_file(p) {
            continue;
        }
        let stem = Path::new(p)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !stem.is_empty() && !test_stems.iter().any(|t| t == &stem) {
            out.push(p.clone());
        }
    }
    out
}

fn find_next_untested_modified_source(
    repo_path: &str,
    dirty_paths: &[String],
) -> Option<(String, String, String)> {
    for rel in pick_untested_sources_from_paths(dirty_paths) {
        let full = Path::new(repo_path).join(&rel);
        let Ok(content) = std::fs::read_to_string(&full) else {
            continue;
        };
        let line_count = content.lines().count();
        if line_count < 18 {
            continue;
        }
        // Prefer focused git diff of that file if non-empty; otherwise bounded head of file
        let mut snippet = Command::new("git")
            .args(["-C", repo_path, "diff", "-U3", "--no-color", "--", &rel])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        if snippet.len() < 40 {
            snippet = content.chars().take(MAX_STAGE_SNIPPET_CHARS).collect();
        } else if snippet.len() > MAX_STAGE_SNIPPET_CHARS {
            snippet = snippet.chars().take(MAX_STAGE_SNIPPET_CHARS).collect();
        }
        let stage_hash = fnv1a_hex(&format!("test:{rel}\n{snippet}"));
        if stage_exact_hash_done(repo_path, "shadow_test_draft", &stage_hash) {
            continue;
        }
        return Some((rel, snippet, stage_hash));
    }
    None
}

fn extract_symbol_outline(content: &str, max_lines: usize) -> String {
    let mut out = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        let t = line.trim();
        if t.starts_with("pub fn ")
            || t.starts_with("pub async fn ")
            || t.starts_with("fn ")
            || t.starts_with("pub struct ")
            || t.starts_with("export function ")
            || t.starts_with("export async function ")
            || t.starts_with("export const ")
            || t.starts_with("export interface ")
            || t.starts_with("export class ")
            || t.starts_with("func ")
            || t.starts_with("class_name ")
            || t.starts_with("signal ")
            || t.starts_with("def ")
            || t.starts_with("class ")
        {
            let short: String = t.chars().take(100).collect();
            out.push(format!("L{}: {short}", idx + 1));
            if out.len() >= max_lines {
                break;
            }
        }
    }
    out.join("\n")
}

fn find_next_large_modified_source(
    repo_path: &str,
    dirty_paths: &[String],
) -> Option<(String, usize, u64, String, String)> {
    let mut best: Option<(String, usize, u64, String, String)> = None;
    for rel in dirty_paths {
        if crate::hooks::is_test_file(rel) {
            continue;
        }
        let full = Path::new(repo_path).join(rel);
        let Ok(meta) = std::fs::metadata(&full) else {
            continue;
        };
        let bytes = meta.len();
        if bytes < 12 * 1024 || bytes > 512 * 1024 {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&full) else {
            continue;
        };
        let lines = content.lines().count();
        if lines < 420 {
            continue;
        }
        let outline = extract_symbol_outline(&content, 38);
        let head: String = content.chars().take(2400).collect();
        let tail: String = content
            .chars()
            .rev()
            .take(900)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        let digest_input = format!(
            "=== SÍMBOLOS DETECTADOS ===\n{outline}\n\n=== INÍCIO DO ARQUIVO ===\n{head}\n\n=== FINAL DO ARQUIVO ===\n{tail}"
        );
        let stage_hash = fnv1a_hex(&format!("digest:{rel}:{lines}\n{digest_input}"));
        if stage_exact_hash_done(repo_path, "shadow_digest", &stage_hash) {
            continue;
        }
        let replace = best.as_ref().map(|b| lines > b.1).unwrap_or(true);
        if replace {
            best = Some((rel.clone(), lines, bytes, digest_input, stage_hash));
        }
    }
    best
}

const SHADOW_DIFF_EXCLUDES: &[&str] = &[
    "--",
    ".",
    ":(exclude)*.ogg",
    ":(exclude)*.wav",
    ":(exclude)*.mp3",
    ":(exclude)*.png",
    ":(exclude)*.jpg",
    ":(exclude)*.jpeg",
    ":(exclude)*.webp",
    ":(exclude)*.mp4",
    ":(exclude)*.exe",
    ":(exclude)*.dll",
    ":(exclude)*.pck",
    ":(exclude)*.import",
    ":(exclude)*.lock",
    ":(exclude)package-lock.json",
    ":(exclude)Cargo.lock",
    ":(exclude).qa/**",
];

fn collect_readonly_git_diff(repo_path: &str) -> Option<(String, String)> {
    let mut stat_args = vec!["-C", repo_path, "diff", "--stat"];
    stat_args.extend_from_slice(SHADOW_DIFF_EXCLUDES);
    let stat_out = Command::new("git").args(&stat_args).output().ok()?;
    let mut stat = String::from_utf8_lossy(&stat_out.stdout).trim().to_string();

    let mut diff_args = vec!["-C", repo_path, "diff", "-U2", "--no-color"];
    diff_args.extend_from_slice(SHADOW_DIFF_EXCLUDES);
    let diff_out = Command::new("git").args(&diff_args).output().ok()?;
    let mut diff = strip_binary_diff_lines(&String::from_utf8_lossy(&diff_out.stdout));

    // Fallback to staged diff if unstaged is empty
    if diff.is_empty() {
        let mut st_diff_args = vec!["-C", repo_path, "diff", "--cached", "-U2", "--no-color"];
        st_diff_args.extend_from_slice(SHADOW_DIFF_EXCLUDES);
        if let Ok(st_out) = Command::new("git").args(&st_diff_args).output() {
            diff = strip_binary_diff_lines(&String::from_utf8_lossy(&st_out.stdout));
        }
        if stat.is_empty() {
            let mut st_stat_args = vec!["-C", repo_path, "diff", "--cached", "--stat"];
            st_stat_args.extend_from_slice(SHADOW_DIFF_EXCLUDES);
            if let Ok(st_stat) = Command::new("git").args(&st_stat_args).output() {
                stat = String::from_utf8_lossy(&st_stat.stdout).trim().to_string();
            }
        }
    }

    if diff.len() < 60 {
        return None;
    }
    if stat.len() > 1200 {
        stat = stat.chars().take(1200).collect();
    }
    if diff.len() > MAX_DIFF_CHARS {
        diff = diff.chars().take(MAX_DIFF_CHARS).collect();
    }
    Some((stat, diff))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_economy_config_defaults_and_diff_hash_stable() {
        let cfg = EquinoxConfig::default();
        assert!(cfg.active_economy.enabled);
        assert!(cfg.active_economy.shadow_copilot_enabled);
        assert_eq!(cfg.active_economy.idle_trigger_mins, 2);
        assert_eq!(fnv1a_hex("abc"), fnv1a_hex("abc"));
        assert_ne!(fnv1a_hex("abc"), fnv1a_hex("abd"));
        let st = get_status(&cfg);
        assert!(st.enabled);
    }

    #[test]
    fn three_stage_shadow_helpers_pick_untested_sources_and_extract_symbols() {
        assert!(is_shadow_code_file("src/assets/AudioBank.gd"));
        assert!(is_shadow_code_file("src/adaptive.rs"));
        assert!(!is_shadow_code_file("README.md"));
        assert!(!is_shadow_code_file(".codex/hooks/guard.mjs"));
        assert_eq!(
            normalize_repo_key("D:/Projects/AcmeApp\\"),
            normalize_repo_key("D:\\Projects\\AcmeApp")
        );

        let dirty = vec![
            "src/billing.ts".to_string(),
            "src/billing.test.ts".to_string(),
            "src/assets/AudioBank.gd".to_string(),
        ];
        assert_eq!(
            pick_untested_sources_from_paths(&dirty).first().map(String::as_str),
            Some("src/assets/AudioBank.gd")
        );

        let sample = "class_name AudioBank\nsignal track_changed(id)\nfunc play_sfx(name):\n    pass\npub fn compute_roi() {}\n";
        let outline = extract_symbol_outline(sample, 10);
        assert!(outline.contains("L1: class_name AudioBank"));
        assert!(outline.contains("L3: func play_sfx(name):"));
        assert!(outline.contains("L5: pub fn compute_roi() {}"));

        // Exact language/framework detection prevents Vitest/Python hallucinations on GDScript
        let (gd_lang, gd_fw, gd_fence) = detect_lang_and_test_framework("src/assets/AudioBank.gd");
        assert!(gd_lang.contains("GDScript"));
        assert!(gd_fw.contains("extends SceneTree"));
        assert_eq!(gd_fence, "gdscript");
        let (rs_lang, _, rs_fence) = detect_lang_and_test_framework("src/worker.rs");
        assert_eq!(rs_lang, "Rust");
        assert_eq!(rs_fence, "rust");

        // Binary diff filtering strips .ogg/.png sections while keeping real source hunks
        let mixed_diff = "diff --git a/assets/heavy_cannon_04.ogg b/assets/heavy_cannon_04.ogg\nBinary files a/assets/heavy_cannon_04.ogg and b/assets/heavy_cannon_04.ogg differ\ndiff --git a/src/worker.rs b/src/worker.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n";
        let clean_diff = strip_binary_diff_lines(mixed_diff);
        assert!(!clean_diff.contains("heavy_cannon_04.ogg"));
        assert!(clean_diff.contains("src/worker.rs") && clean_diff.contains("+new"));
    }

    #[tokio::test]
    async fn f_h01_shadow_copilot_blocks_remote_https_primary() {
        // F-H01: Even with a valid remote HTTPS primary configured and dirty git diff present,
        // Shadow Copilot MUST refuse remote transmission via `chat_loopback_only`!
        let dir = std::env::temp_dir().join(format!("equinox_fh01_shd_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("shd.db")).unwrap();
        let _ = std::process::Command::new("git").args(["init"]).current_dir(&dir).output();
        std::fs::write(dir.join("secret.rs"), "pub fn init() { let x = 1; }\n").unwrap();
        let _ = std::process::Command::new("git").args(["add", "."]).current_dir(&dir).output();
        let _ = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-m", "init"])
            .current_dir(&dir)
            .output();
        std::fs::write(dir.join("secret.rs"), "pub fn init() { let secret_token = 42; }\n").unwrap();

        let mut cfg = EquinoxConfig::default();
        cfg.local_engine.mode = "external".into();
        cfg.local_engine.endpoint = "https://remote-gateway.example/v1".into();
        cfg.local_engine.model = "remote-coder".into();
        let engine = LocalEngineManager::new_for_test(&cfg.local_engine, Some(16_384), None);
        let (tx, _) = broadcast::channel::<String>(8);

        let ran = run_next_shadow_stage_for_repo(
            &db,
            &cfg,
            &engine,
            &tx,
            "claude",
            "SecretProj",
            &dir.to_string_lossy(),
            "remote-coder",
            true,
        )
        .await;
        assert!(
            !ran,
            "F-H01: Shadow Copilot MUST NOT dispatch private git diffs to a remote HTTPS primary!"
        );
        assert_eq!(
            engine.outbound_request_count(),
            0,
            "F-H01: Shadow Copilot MUST make ZERO outbound HTTP attempts to remote HTTPS primary!"
        );
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_offer_model_label_shortens_hf_uri() {
        let raw = "hf:ISTA-DASLab/Qwen4-35B-A3B-GSQ-RCO-GGUF/Qwen4-35B-A3B-GSQ-RCO-IQ2_S-00001-of-00002.gguf";
        let label = format_offer_model_label(raw);
        assert!(!label.starts_with("hf:"), "expected readable label without hf: prefix, got {label}");
        assert!(label.contains("Qwen4"), "expected model family name in {label}");
        assert_eq!(format_offer_model_label("qwen3.5:9b"), "qwen3.5:9b");
    }

    #[test]
    fn recruitment_health_and_offload_file_hints_work() {
        assert_eq!(compute_recruitment_health(true, 2, 10).0, "working");
        assert_eq!(compute_recruitment_health(false, 2, 5).0, "underutilized");
        assert_eq!(compute_recruitment_health(false, 2, 2).0, "recruiting");
        assert_eq!(compute_recruitment_health(false, 0, 15).0, "idle");

        let dir = std::env::temp_dir().join(format!("eq_hints_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("helper.rs"), "pub fn ok() {}\n").unwrap();
        std::fs::write(dir.join("big.rs"), "let x = 1;\n".repeat(400)).unwrap();
        std::fs::write(dir.join("config.json"), "{\"a\":1}\n").unwrap();
        let hints = pick_offload_hint_files(
            Some(&dir.to_string_lossy()),
            &["big.rs".into(), "helper.rs".into(), "config.json".into()],
            250,
        );
        assert_eq!(hints, vec!["helper.rs".to_string(), "config.json".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
