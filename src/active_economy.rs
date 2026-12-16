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

const MAX_SHADOW_HISTORY: usize = 8;
const MAX_DIFF_CHARS: usize = 5400;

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
    active_offers: HashMap<String, ActiveWorkOffer>,
    last_offer_sent_at: HashMap<String, Instant>,
    last_shadow_by_repo: HashMap<String, (String, Instant)>, // repo -> (diff_hash, when)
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

    ActiveEconomyStatus {
        enabled: cfg.active_economy.enabled,
        shadow_copilot_enabled: cfg.active_economy.shadow_copilot_enabled,
        running_shadow: g.running_shadow,
        current_action_pt: g.current_action_pt.clone(),
        gpu_idle_mins: g.gpu_idle_mins,
        active_offers: offers,
        recent_shadows: g.recent_shadows.iter().cloned().collect(),
        total_offers_sent: g.total_offers_sent,
        total_shadow_runs: g.total_shadow_runs,
        total_tokens_saved: g.total_tokens_saved,
        last_patrol_at: g.last_patrol_at.clone(),
        last_solicitation_pt: g.last_solicitation_pt.clone(),
    }
}

pub fn update_config(cfg: &mut EquinoxConfig, req: UpdateActiveEconomyReq) -> ActiveEconomyConfig {
    if let Some(en) = req.enabled {
        cfg.active_economy.enabled = en;
    }
    if let Some(sh) = req.shadow_copilot_enabled {
        cfg.active_economy.shadow_copilot_enabled = sh;
    }
    if let Some(idle) = req.idle_trigger_mins {
        cfg.active_economy.idle_trigger_mins = idle.clamp(1, 30);
    }
    if let Some(cd) = req.solicitation_cooldown_mins {
        cfg.active_economy.solicitation_cooldown_mins = cd.clamp(2, 60);
    }
    if let Some(scd) = req.shadow_cooldown_mins {
        cfg.active_economy.shadow_cooldown_mins = scd.clamp(3, 60);
    }
    let _ = cfg.save();
    if !cfg.active_economy.enabled {
        clear_offers_disk_file();
    }
    cfg.active_economy.clone()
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
    if !force_manual && !env.within_budget {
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
    for proj in &agora_snap.projects {
        for s in &proj.sessions {
            if s.state != "working" && s.state != "needs_attention" {
                continue;
            }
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

    if active_by_provider.is_empty() {
        return get_status(cfg);
    }

    let model_name = if !eng_st.active_model.trim().is_empty() {
        eng_st.active_model.clone()
    } else {
        cfg.local_engine.model.clone()
    };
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
        let allow = crate::adaptive::effective_allowance_for(db, cfg, &target.provider);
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

        let whisper_pt = format!(
            "[Equinox Economia Ativa — GPU Livre] Sua GPU local (`{model_name}`, {vram_free_gb:.1} GB VRAM livre, fila 0 há {idle_str}) está pedindo trabalho enquanto você atua em `{}`{dirty_hint}. Perfil **{}** liberado (até {} arq / ≤{} linhas): delegue 1 fatia agora via `equinox_offload_task(wait=true)` (testes unitários, mocks, i18n, helpers ou refactor focado) ou use `equinox_compress_context` em arquivos grandes para poupar sua cota semanal!",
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
            gpu_model: model_name.clone(),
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
                    subject: format!("GPU Local livre ({model_name}) pedindo 1 fatia {}", allow.spec.code),
                    body: whisper_pt.clone(),
                    thread_id: msg_id,
                    status: "unread".into(),
                    created_at: Utc::now().to_rfc3339(),
                });
            }
        }
    }

    if !disk_offers.is_empty() {
        persist_offers_to_disk(&disk_offers);
    }

    if !solicited_labels.is_empty() {
        solicited_labels.sort();
        let line = format!("Pediu trabalho p/ {} ({})", solicited_labels.join(", "), model_name);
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

    // 2. AUTONOMOUS READ-ONLY SHADOW COPILOT (Local GPU Pre-Review & Test Blueprint on active dirty git diff!)
    if allow_shadow {
        let shadow_candidate = active_by_provider
            .values()
            .filter(|t| t.repo_path.as_deref().map(|r| Path::new(r).is_dir()).unwrap_or(false))
            .max_by_key(|t| t.dirty_files);

        if let Some(cand) = shadow_candidate {
            if let Some(ref repo_path) = cand.repo_path {
                run_shadow_copilot_if_needed(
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
                .await;
            }
        }
    }

    get_status(cfg)
}

async fn run_shadow_copilot_if_needed(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    provider: &str,
    project: &str,
    repo_path: &str,
    model_name: &str,
    force_manual: bool,
) {
    let repo_owned = repo_path.to_string();
    let diff_bundle = tokio::task::spawn_blocking(move || collect_readonly_git_diff(&repo_owned))
        .await
        .ok()
        .flatten();

    let Some((stat_text, diff_text)) = diff_bundle else {
        return;
    };
    let diff_hash = fnv1a_hex(&format!("{stat_text}\n{diff_text}"));

    let shadow_cd = Duration::from_secs(cfg.active_economy.shadow_cooldown_mins.max(3) * 60);
    {
        let g = state().lock().unwrap();
        if !force_manual {
            if let Some((prev_hash, when)) = g.last_shadow_by_repo.get(repo_path) {
                if prev_hash == &diff_hash || when.elapsed() < shadow_cd {
                    return;
                }
            }
        }
    }

    // Mark GPU as actively running Shadow Copilot (pulses the Fluxo topology cable live!)
    {
        let mut g = state().lock().unwrap();
        g.running_shadow = true;
        g.current_action_pt = Some(format!(
            "Shadow Copilot revisando diff de {project} para {}…",
            provider_label(provider)
        ));
    }
    let _ = tx.send(
        json!({
            "type": "active_economy_updated",
            "action": "shadow_started",
            "project": project,
            "provider": provider
        })
        .to_string(),
    );

    let t0 = Instant::now();
    let messages = vec![
        json!({
            "role": "system",
            "content": "Você é o Equinox Shadow Copilot rodando localmente na GPU gratuita ($0) enquanto Claude/Codex/Gemini codam. Analise o git diff fornecido (somente leitura) e responda em português ultra-direto (máx. 220 palavras) com 3 blocos curtos:\n1. **Riscos / Edge Cases** (2–3 pontos concretos com nome de arquivo/função, só se houver risco real)\n2. **Testes Prontos p/ Offload Local** (1–2 sugestões cirúrgicas de testes unitários que podem ser delegadas via equinox_offload_task)\n3. **Resumo p/ IAs Paralelas** (2 bullets para outra IA entender rápido sem ler o diff inteiro)."
        }),
        json!({
            "role": "user",
            "content": format!("Projeto: {project} (ativo em {})\n\n=== GIT DIFF STAT ===\n{stat_text}\n\n=== GIT DIFF (TRECHO) ===\n{diff_text}", provider_label(provider))
        }),
    ];

    let chat_res = engine
        .chat(&cfg.local_engine, &messages, None, 0.15, 520)
        .await;
    let duration_ms = t0.elapsed().as_millis() as u64;

    match chat_res {
        Ok(resp) if !resp.content.trim().is_empty() => {
            let findings = resp.content.trim().to_string();
            let first_line = findings
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty() && !l.starts_with('#'))
                .unwrap_or("Pre-review local concluído")
                .chars()
                .take(120)
                .collect::<String>();
            let raw_tokens = ((stat_text.len() + diff_text.len()) as i64 / 4).max(600);
            let out_tokens = (findings.len() as i64 / 4).max(120);
            let tokens_saved = (raw_tokens + 1800).saturating_sub(out_tokens).max(400);

            let item = ShadowReviewItem {
                id: format!("shd_{}", &Uuid::new_v4().simple().to_string()[..10]),
                provider: provider.to_string(),
                project: project.to_string(),
                repo_path: repo_path.to_string(),
                diff_hash: diff_hash.clone(),
                model: model_name.to_string(),
                summary_pt: first_line.clone(),
                findings_md: findings.clone(),
                tokens_saved,
                duration_ms,
                created_at: Utc::now().to_rfc3339(),
            };

            // Persist into Shared Brain + Provider Inbox + Telemetry!
            let _ = db.insert_memory(NewMemory {
                kind: "shadow_review".into(),
                scope: project.to_string(),
                title: format!("Shadow Pre-Review ({model_name}): {project}"),
                content: findings.clone(),
                source_provider: "local_gpu".into(),
                tags: vec!["shadow_copilot".into(), "active_economy".into(), provider.into()],
                pinned: false,
            });
            let shd_msg_id = format!("msg_{}", &Uuid::new_v4().simple().to_string()[..12]);
            let _ = db.insert_agent_message(&AgentMessage {
                id: shd_msg_id.clone(),
                from_provider: "local_gpu".into(),
                to_provider: provider.to_string(),
                project: project.to_string(),
                subject: format!("Shadow Pre-Review grátis ($0) em {project}"),
                body: findings.clone(),
                thread_id: shd_msg_id,
                status: "unread".into(),
                created_at: Utc::now().to_rfc3339(),
            });
            let _ = db.log_event(
                "shadow_review",
                provider,
                &format!("Shadow Copilot revisou {project} ({}s · ~{} tok poupados)", (duration_ms / 1000).max(1), tokens_saved),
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
                g.last_shadow_by_repo
                    .insert(repo_path.to_string(), (diff_hash, Instant::now()));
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
                    "project": project,
                    "provider": provider,
                    "tokens_saved": tokens_saved
                })
                .to_string(),
            );
            let _ = tx.send(json!({"type": "telemetry_updated", "kind": "shadow_review"}).to_string());
        }
        _ => {
            if let Ok(mut g) = state().lock() {
                g.running_shadow = false;
                g.current_action_pt = None;
            }
            let _ = tx.send(json!({"type": "active_economy_updated", "action": "shadow_skipped"}).to_string());
        }
    }
}

fn collect_readonly_git_diff(repo_path: &str) -> Option<(String, String)> {
    let stat_out = Command::new("git")
        .args(["-C", repo_path, "diff", "--stat"])
        .output()
        .ok()?;
    let mut stat = String::from_utf8_lossy(&stat_out.stdout).trim().to_string();

    let diff_out = Command::new("git")
        .args(["-C", repo_path, "diff", "-U2", "--no-color"])
        .output()
        .ok()?;
    let mut diff = String::from_utf8_lossy(&diff_out.stdout).trim().to_string();

    // Fallback to staged diff if unstaged is empty
    if diff.is_empty() {
        if let Ok(st_out) = Command::new("git")
            .args(["-C", repo_path, "diff", "--cached", "-U2", "--no-color"])
            .output()
        {
            diff = String::from_utf8_lossy(&st_out.stdout).trim().to_string();
        }
        if stat.is_empty() {
            if let Ok(st_stat) = Command::new("git")
                .args(["-C", repo_path, "diff", "--cached", "--stat"])
                .output()
            {
                stat = String::from_utf8_lossy(&st_stat.stdout).trim().to_string();
            }
        }
    }

    if diff.len() < 40 {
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
}
