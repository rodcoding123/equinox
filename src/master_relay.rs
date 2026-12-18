//! Equinox v5.14.0 — Active Master Cross-Provider Orchestrator & Proactive Flow Watchdog.
//!
//! Eliminates silent overnight stalls between Claude, Codex, Antigravity/Gemini, and Local GPU:
//! 1. **Mid-Turn Active Inbox Whispers (<0.2ms):** persists unread peer-to-peer messages to
//!    `~/.equinox/urgent_inbox.json` so active Claude/Codex hooks inject new sibling missions
//!    and file locks right inside ongoing turns without waiting for manual polling.
//! 2. **Cross-Provider Session Spawner (`equinox_spawn_session`):** lets ANY provider or the
//!    Equinox Dashboard directly launch autonomous Claude, Codex, AGY/Gemini CLI, or Local GPU
//!    sessions (or enqueue into the native Antigravity Relay Dispatch Queue).
//! 3. **45s Proactive Flow Watchdog (`spawn_watchdog_loop`):**
//!    - Purges expired `file_leases` automatically so crashed/finished agents never deadlock peers.
//!    - Detects unanswered peer-to-peer missions (>90s unread while target is idle) and proactively
//!      auto-wakes the target provider (via CLI or Antigravity Dispatch Queue + desktop toast) with
//!      strict 10-minute anti-loop cooldown per `(to_provider, project)`.
//!    - Guards stalled spawned CLI sessions (>25m) and posts structured completion/error replies
//!      back to the coordinator in Equinox Inbox automatically!

use crate::config::{EquinoxConfig, which_binary};
use crate::db::{AgentMessage, Db, SpawnedSession};
use crate::llm::LocalEngineManager;
use crate::notify;
use crate::orchestrator::{self, SendAgentMsgReq};
use crate::providers;
use crate::worker::{self, DispatchWorkOrderReq};
use anyhow::{Result, anyhow};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{RwLock, broadcast};
use uuid::Uuid;

const URGENT_WHISPER_COOLDOWN_SECS: i64 = 90;
const AUTO_WAKE_MIN_AGE_SECS: i64 = 480; // 8m (active sessions receive <0.2ms mid-turn whispers immediately at 0s)
const AUTO_WAKE_MAX_AGE_SECS: i64 = 4 * 3600;
const AUTO_WAKE_COOLDOWN_SECS: u64 = 900; // 15 min per (target_provider, project) anti-loop guard
const ACTIVE_PEER_WINDOW_SECS: i64 = 480; // 8m recent activity guard against colliding CLI spawns

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UrgentInboxEntry {
    pub id: String,
    pub from_provider: String,
    pub to_provider: String,
    pub project: String,
    pub subject: String,
    pub body_preview: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SpawnSessionReq {
    /// "claude" | "codex" | "gemini" | "local"
    pub target_provider: String,
    #[serde(default = "default_requester")]
    pub requested_by: String,
    #[serde(default)]
    pub model: Option<String>,
    pub repo_path: String,
    #[serde(default)]
    pub project: Option<String>,
    pub title: String,
    pub prompt: String,
    /// When true, appends instructions for the spawned agent to keep polling Equinox Inbox
    #[serde(default)]
    pub keep_listening: bool,
}

fn default_requester() -> String {
    "dashboard".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct AckSpawnedSessionReq {
    /// "dispatched_to_app" | "running" | "succeeded" | "failed"
    pub status: String,
    #[serde(default)]
    pub external_session_id: Option<String>,
    #[serde(default)]
    pub output_summary: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ToggleWatchdogReq {
    pub auto_wake_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MasterChannelsStatus {
    pub claude_cli: bool,
    pub codex_cli: bool,
    pub agy_cli: bool,
    pub gemini_cli: bool,
    pub antigravity_relay_seen_at: Option<String>,
    pub antigravity_relay_online: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MasterRelayStatus {
    pub auto_wake_enabled: bool,
    pub channels: MasterChannelsStatus,
    pub last_patrol_at: Option<String>,
    pub auto_wakes_triggered: u64,
    pub expired_leases_cleaned: u64,
    pub expiring_soon_leases: usize,
    pub urgent_unread_peer_messages: usize,
    pub pending_dispatch_count: usize,
    pub recent_sessions: Vec<SpawnedSession>,
    pub last_action_pt: Option<String>,
    pub antigravity_relay_prompt: String,
}

struct WatchdogInner {
    auto_wake_enabled: bool,
    last_patrol_at: Option<String>,
    auto_wakes_triggered: u64,
    expired_leases_cleaned: u64,
    last_action_pt: Option<String>,
    antigravity_relay_seen_at: Option<String>,
    antigravity_relay_instant: Option<Instant>,
    last_wake_by_key: HashMap<(String, String), Instant>, // (to_provider, project_lower) -> when
    promoted_msg_ids: HashSet<String>,
}

impl Default for WatchdogInner {
    fn default() -> Self {
        Self {
            auto_wake_enabled: true,
            last_patrol_at: None,
            auto_wakes_triggered: 0,
            expired_leases_cleaned: 0,
            last_action_pt: None,
            antigravity_relay_seen_at: None,
            antigravity_relay_instant: None,
            last_wake_by_key: HashMap::new(),
            promoted_msg_ids: HashSet::new(),
        }
    }
}

fn state() -> &'static Mutex<WatchdogInner> {
    static S: OnceLock<Mutex<WatchdogInner>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(WatchdogInner::default()))
}

fn urgent_inbox_disk_path() -> std::path::PathBuf {
    EquinoxConfig::home_dir().join("urgent_inbox.json")
}

fn urgent_whisper_marker_path(provider_id: &str) -> std::path::PathBuf {
    EquinoxConfig::home_dir().join(format!("urgent_inbox_ts_{provider_id}.txt"))
}

fn is_peer_provider(p: &str) -> bool {
    matches!(
        p.trim().to_ascii_lowercase().as_str(),
        "claude" | "codex" | "gemini" | "antigravity" | "dashboard"
    )
}

fn norm_provider(p: &str) -> String {
    let l = p.trim().to_ascii_lowercase();
    if l.contains("claude") {
        "claude".into()
    } else if l.contains("codex") || l.contains("openai") {
        "codex".into()
    } else if l.contains("gemini") || l.contains("antigravity") || l.contains("agy") {
        "gemini".into()
    } else if l.contains("local") {
        "local".into()
    } else {
        l
    }
}

/// Marks any unread peer message as `read` if the recipient ALREADY sent a newer message back
/// to the sender on the same project (case-insensitive). Returns how many ghost unreads were healed.
pub fn sweep_replied_peer_messages(db: &Db) -> usize {
    let all_msgs = match db.list_agent_messages(None, false, 80) {
        Ok(m) => m,
        Err(_) => return 0,
    };
    let mut latest_reply: HashMap<(String, String, String), chrono::DateTime<Utc>> = HashMap::new();
    for m in &all_msgs {
        if !is_peer_provider(&m.from_provider) {
            continue;
        }
        let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&m.created_at) else {
            continue;
        };
        let dt_utc = dt.with_timezone(&Utc);
        let key = (
            norm_provider(&m.from_provider),
            norm_provider(&m.to_provider),
            m.project.trim().to_ascii_lowercase(),
        );
        latest_reply
            .entry(key)
            .and_modify(|cur| {
                if dt_utc > *cur {
                    *cur = dt_utc;
                }
            })
            .or_insert(dt_utc);
    }

    let mut healed = 0usize;
    for m in &all_msgs {
        if m.status != "unread" || !is_peer_provider(&m.from_provider) {
            continue;
        }
        let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&m.created_at) else {
            continue;
        };
        let dt_utc = dt.with_timezone(&Utc);
        let from_p = norm_provider(&m.from_provider);
        let to_p = norm_provider(&m.to_provider);
        let proj = m.project.trim().to_ascii_lowercase();
        if let Some(reply_dt) = latest_reply.get(&(to_p, from_p, proj)) {
            if *reply_dt > dt_utc {
                if db.mark_agent_message_status(&m.id, "read").unwrap_or(false) {
                    healed += 1;
                }
            }
        }
    }
    healed
}

/// Returns `true` for receipt/status/telemetry subjects that should NOT trigger
/// mid-turn urgent whispers, urgent-inbox counters, or Watchdog auto-wake spawns.
pub fn is_non_actionable_subject(subject: &str) -> bool {
    let trimmed = subject.trim();
    let subj_l = trimmed.to_ascii_lowercase();
    trimmed.starts_with("[Spawn ")
        || trimmed.contains("[Auto-Wake]")
        || subj_l.starts_with("[falha ")
        || subj_l.starts_with("[concluído ")
        || subj_l.starts_with("[concluido ")
        || subj_l.starts_with("[overwatch]")
        || subj_l == "ack"
        || subj_l.starts_with("ack ")
        || subj_l.starts_with("ack:")
        || subj_l.contains("] ack ")
        || subj_l.contains("| ack ")
        || subj_l.contains("· ack ")
}

/// Persists ONLY genuinely unanswered, recent, actionable unread peer-to-peer messages (`codex`/`claude`/`gemini`/`dashboard`)
/// to `~/.equinox/urgent_inbox.json` so PreToolUse hooks can inject them mid-turn in <0.2ms.
/// Stale broadcast messages (`to_provider == "all"` >45m old), direct messages >4h old, and ACK/status receipts are skipped.
pub fn sync_urgent_inbox_disk_cache(db: &Db) -> usize {
    let _ = sweep_replied_peer_messages(db);
    let msgs = match db.list_agent_messages(None, true, 40) {
        Ok(m) => m,
        Err(_) => return 0,
    };
    let now = Utc::now();
    let entries: Vec<UrgentInboxEntry> = msgs
        .into_iter()
        .filter(|m| m.status == "unread" && is_peer_provider(&m.from_provider))
        .filter(|m| !m.from_provider.eq_ignore_ascii_case(&m.to_provider))
        .filter(|m| !is_non_actionable_subject(&m.subject))
        .filter(|m| {
            let age = chrono::DateTime::parse_from_rfc3339(&m.created_at)
                .map(|dt| (now - dt.with_timezone(&Utc)).num_seconds())
                .unwrap_or(0);
            let max_age = if m.to_provider.eq_ignore_ascii_case("all") {
                2700 // 45m max for broad "all" broadcasts
            } else {
                AUTO_WAKE_MAX_AGE_SECS // 4h max for direct peer messages
            };
            age <= max_age
        })
        .take(20)
        .map(|m| UrgentInboxEntry {
            id: m.id,
            from_provider: norm_provider(&m.from_provider),
            to_provider: norm_provider(&m.to_provider),
            project: m.project,
            subject: m.subject,
            body_preview: m.body.chars().take(260).collect(),
            created_at: m.created_at,
        })
        .collect();
    let count = entries.len();
    if !cfg!(test) {
        if let Ok(txt) = serde_json::to_string(&entries) {
            let _ = std::fs::write(urgent_inbox_disk_path(), txt);
        }
    }
    count
}

/// Fast (<0.2ms) mid-turn hook whisper for unread peer-to-peer messages targeting `provider_id`.
/// Rate-limited to once every 90s per provider so active sessions receive live peer instructions
/// without ever spamming or blocking edits.
pub fn pop_urgent_inbox_whisper(provider_id: &str) -> Option<String> {
    if cfg!(test) {
        return None;
    }
    let raw = std::fs::read_to_string(urgent_inbox_disk_path()).ok()?;
    let entries: Vec<UrgentInboxEntry> = serde_json::from_str(&raw).ok()?;
    let p_norm = norm_provider(provider_id);
    let hits: Vec<&UrgentInboxEntry> = entries
        .iter()
        .filter(|e| e.to_provider == p_norm || e.to_provider == "all")
        .take(3)
        .collect();
    if hits.is_empty() {
        return None;
    }

    let now_epoch = Utc::now().timestamp();
    let marker = urgent_whisper_marker_path(&p_norm);
    if let Ok(prev) = std::fs::read_to_string(&marker) {
        if let Ok(ts) = prev.trim().parse::<i64>() {
            if now_epoch - ts < URGENT_WHISPER_COOLDOWN_SECS {
                return None;
            }
        }
    }
    let _ = std::fs::write(&marker, now_epoch.to_string());

    Some(format_urgent_inbox_whisper(&p_norm, &hits))
}

pub fn format_urgent_inbox_whisper(provider_id: &str, hits: &[&UrgentInboxEntry]) -> String {
    let lines: Vec<String> = hits
        .iter()
        .map(|h| {
            format!(
                "- [{} de {} · {}]: \"{}\" — {}",
                h.id,
                h.from_provider.to_uppercase(),
                h.project,
                h.subject,
                h.body_preview.replace('\n', " ")
            )
        })
        .collect();
    format!(
        "[Equinox Inbox ATIVA — {} recado(s) novo(s) de IA parceira]\n{}\nAÇÃO: chame `equinox_agent_inbox(provider=\"{provider_id}\", unread_only=true)` para ler tudo e responda via `equinox_agent_send` para manter a sincronia sem parar o fluxo!",
        hits.len(),
        lines.join("\n")
    )
}

pub fn record_antigravity_relay_heartbeat() {
    if let Ok(mut g) = state().lock() {
        g.antigravity_relay_seen_at = Some(Utc::now().to_rfc3339());
        g.antigravity_relay_instant = Some(Instant::now());
    }
}

pub fn set_auto_wake_enabled(enabled: bool) -> bool {
    if let Ok(mut g) = state().lock() {
        g.auto_wake_enabled = enabled;
    }
    enabled
}

pub fn build_antigravity_relay_prompt() -> String {
    "Atue como o Equinox Antigravity Relay Daemon (standing background automation). Arme um `schedule(CronExpression=\"*/2 * * * *\", IsDaemon=true, Prompt=\"Verifique GET http://127.0.0.1:7420/api/orchestrator/dispatch-queue?provider=gemini. Para cada item com status=queued, abra uma nova conversa via ConversationService/CreateConversation no projeto correspondente usando o modelo solicitado (padrão gemini-4-neon-xhigh) passando o prompt da missão + instrução de responder ao remetente via equinox_agent_send, e confirme com POST http://127.0.0.1:7420/api/orchestrator/sessions/{id}/ack {status:'dispatched_to_app', external_session_id:'<conv_id>'}.\")` e rode a primeira checagem imediatamente agora.".to_string()
}

fn cached_cli_channels(cfg: &EquinoxConfig) -> (bool, bool, bool, bool) {
    static CACHE: OnceLock<Mutex<Option<(Instant, (bool, bool, bool, bool))>>> = OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(g) = lock.lock() {
        if let Some((ts, vals)) = *g {
            if ts.elapsed() < Duration::from_secs(300) {
                return vals;
            }
        }
    }
    let vals = (
        which_binary(&cfg.providers.claude_bin).is_some(),
        which_binary(&cfg.providers.codex_bin).is_some(),
        which_binary("agy").is_some(),
        which_binary(&cfg.providers.gemini_bin).is_some(),
    );
    if let Ok(mut g) = lock.lock() {
        *g = Some((Instant::now(), vals));
    }
    vals
}

pub fn get_status(db: &Db, cfg: &EquinoxConfig) -> MasterRelayStatus {
    let (claude_cli, codex_cli, agy_cli, gemini_cli) = cached_cli_channels(cfg);

    let now = Utc::now();
    let recent_sessions = db.list_spawned_sessions(20).unwrap_or_default();
    let pending_dispatch_count = recent_sessions.iter().filter(|s| s.status == "queued").count();
    let urgent_unread_peer_messages = db
        .list_agent_messages(None, true, 40)
        .map(|msgs| {
            msgs.into_iter()
                .filter(|m| m.status == "unread" && is_peer_provider(&m.from_provider))
                .filter(|m| !m.from_provider.eq_ignore_ascii_case(&m.to_provider))
                .filter(|m| !is_non_actionable_subject(&m.subject))
                .filter(|m| {
                    let age = chrono::DateTime::parse_from_rfc3339(&m.created_at)
                        .map(|dt| (now - dt.with_timezone(&Utc)).num_seconds())
                        .unwrap_or(0);
                    let max_age = if m.to_provider.eq_ignore_ascii_case("all") {
                        2700
                    } else {
                        AUTO_WAKE_MAX_AGE_SECS
                    };
                    age <= max_age
                })
                .count()
        })
        .unwrap_or(0);

    let expiring_soon_leases = db
        .list_active_leases(None)
        .map(|leases| {
            leases
                .into_iter()
                .filter(|l| {
                    chrono::DateTime::parse_from_rfc3339(&l.expires_at)
                        .map(|dt| {
                            let rem = (dt.with_timezone(&Utc) - now).num_seconds();
                            rem > 0 && rem <= 20 * 60
                        })
                        .unwrap_or(false)
                })
                .count()
        })
        .unwrap_or(0);

    let g = state().lock().unwrap();
    let relay_online = g
        .antigravity_relay_instant
        .map(|t| t.elapsed() < Duration::from_secs(360))
        .unwrap_or(false);

    MasterRelayStatus {
        auto_wake_enabled: g.auto_wake_enabled,
        channels: MasterChannelsStatus {
            claude_cli,
            codex_cli,
            agy_cli,
            gemini_cli,
            antigravity_relay_seen_at: g.antigravity_relay_seen_at.clone(),
            antigravity_relay_online: relay_online,
        },
        last_patrol_at: g.last_patrol_at.clone(),
        auto_wakes_triggered: g.auto_wakes_triggered,
        expired_leases_cleaned: g.expired_leases_cleaned,
        expiring_soon_leases,
        urgent_unread_peer_messages,
        pending_dispatch_count,
        recent_sessions,
        last_action_pt: g.last_action_pt.clone(),
        antigravity_relay_prompt: build_antigravity_relay_prompt(),
    }
}

/// Universal Master Orchestrator spawner: launches a cross-provider session on Claude, Codex,
/// Antigravity/Gemini (via `agy`/`gemini` CLI OR the native Antigravity Dispatch Queue), or Local GPU.
pub async fn spawn_provider_session(
    db: Db,
    cfg: EquinoxConfig,
    engine: LocalEngineManager,
    tx: broadcast::Sender<String>,
    req: SpawnSessionReq,
) -> Result<SpawnedSession> {
    let target = norm_provider(&req.target_provider);
    if !matches!(target.as_str(), "claude" | "codex" | "gemini" | "local") {
        return Err(anyhow!(
            "Provedor alvo inválido `{}`. Use `claude`, `codex`, `gemini` ou `local`.",
            req.target_provider
        ));
    }
    if req.title.trim().is_empty() || req.prompt.trim().is_empty() {
        return Err(anyhow!("`title` e `prompt` são obrigatórios."));
    }

    let repo_clean = req.repo_path.trim().to_string();
    let project = req
        .project
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            Path::new(&repo_clean)
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Projeto")
                .to_string()
        });
    let requester = norm_provider(&req.requested_by);
    let now = Utc::now().to_rfc3339();
    let sid = format!("ses_{}", &Uuid::new_v4().simple().to_string()[..10]);

    let full_prompt = if req.keep_listening {
        format!(
            "{}\n\n[Equinox Master Relay]\n- Projeto: `{}` (`{}`)\n- Solicitado por: `{}` (sessão `{}`)\n- Antes de editar arquivos, reserve-os com `equinox_lease_files` e reporte progresso/conclusão via `equinox_agent_send(from_provider=\"{}\", to_provider=\"{}\", project=\"{}\", ...)`.\n- Se estiver no Antigravity e precisar manter o turno ativo durante a madrugada, arme `schedule(CronExpression=\"*/4 * * * *\", ...)` para continuar lendo `equinox_agent_inbox(provider=\"gemini\", unread_only=true)`.",
            req.prompt.trim(),
            project,
            repo_clean,
            requester,
            sid,
            target,
            if requester == "dashboard" { "all" } else { requester.as_str() },
            project
        )
    } else {
        format!(
            "{}\n\n[Equinox Master Relay] Projeto: `{}` (`{}`). Ao concluir ou bloquear, reporte via `equinox_agent_send(from_provider=\"{}\", to_provider=\"{}\", project=\"{}\")`.",
            req.prompt.trim(),
            project,
            repo_clean,
            target,
            if requester == "dashboard" { "all" } else { requester.as_str() },
            project
        )
    };

    // 1. Local GPU target -> delegate straight to Equinox's unified Local GPU Work Order queue!
    if target == "local" {
        let wo = worker::create_work_order(
            &db,
            &cfg,
            DispatchWorkOrderReq {
                title: req.title.clone(),
                spec: req.prompt.clone(),
                repo_path: repo_clean.clone(),
                files_hint: Vec::new(),
                verify_cmd: None,
                use_worktree: None,
                requested_by: requester.clone(),
                max_steps: None,
                escalate_to: None,
                target_engine: Some("local".into()),
            },
        )?;
        let wo_id = wo.id.clone();
        let sess = SpawnedSession {
            id: sid.clone(),
            target_provider: "local".into(),
            requested_by: requester,
            model: Some(cfg.local_engine.model.clone()),
            repo_path: repo_clean,
            project: project.clone(),
            title: req.title.trim().to_string(),
            prompt: full_prompt,
            mode: "local_worker".into(),
            status: "running".into(),
            external_session_id: Some(wo_id.clone()),
            output_summary: Some(format!("Work Order `{wo_id}` enfileirado na GPU local.")),
            error: None,
            created_at: now.clone(),
            started_at: Some(now),
            finished_at: None,
        };
        db.insert_spawned_session(&sess)?;
        let db_c = db.clone();
        let cfg_c = cfg.clone();
        let eng_c = engine.clone();
        let tx_c = tx.clone();
        let mut sess_bg = sess.clone();
        tokio::spawn(async move {
            let res = worker::execute_work_order(db_c.clone(), cfg_c, eng_c, tx_c.clone(), wo_id).await;
            sess_bg.finished_at = Some(Utc::now().to_rfc3339());
            match res {
                Ok(done) => {
                    sess_bg.status = done.status.clone();
                    sess_bg.output_summary = done.summary.clone().or(done.error.clone());
                    sess_bg.error = done.error.clone();
                }
                Err(e) => {
                    sess_bg.status = "failed".into();
                    sess_bg.error = Some(e.to_string());
                }
            }
            let _ = db_c.update_spawned_session(&sess_bg);
            let _ = tx_c.send(json!({"type": "master_relay_updated", "session_id": sess_bg.id}).to_string());
        });
        let _ = tx.send(json!({"type": "master_relay_updated", "session_id": sid}).to_string());
        return Ok(sess);
    }

    // 2. Check if target CLI is available on PATH
    let cli_available = match target.as_str() {
        "claude" => which_binary(&cfg.providers.claude_bin).is_some(),
        "codex" => which_binary(&cfg.providers.codex_bin).is_some(),
        "gemini" => which_binary("agy").is_some() || which_binary(&cfg.providers.gemini_bin).is_some(),
        _ => false,
    };

    // 3. Antigravity App Dispatch Queue mode (when `gemini` has no `agy`/`gemini` CLI on PATH)
    if !cli_available {
        let sess = SpawnedSession {
            id: sid.clone(),
            target_provider: target.clone(),
            requested_by: requester.clone(),
            model: req.model.clone().or_else(|| {
                if target == "gemini" {
                    Some("gemini-4-neon-xhigh".into())
                } else {
                    None
                }
            }),
            repo_path: repo_clean.clone(),
            project: project.clone(),
            title: req.title.trim().to_string(),
            prompt: full_prompt.clone(),
            mode: "antigravity_queue".into(),
            status: "queued".into(),
            external_session_id: None,
            output_summary: Some(if target == "gemini" {
                "Na fila do Antigravity Relay (instale `agy` CLI ou mantenha o Antigravity Relay Daemon ativo para abertura automática!).".into()
            } else {
                format!("CLI `{target}` não encontrado no PATH — enfileirado na caixa de entrada do Equinox.")
            }),
            error: None,
            created_at: now,
            started_at: None,
            finished_at: None,
        };
        db.insert_spawned_session(&sess)?;
        // M27-03: Queued spawn & automatic wake-up inbox notifications MUST stay `note` (never
        // implicitly promoting ordinary unanswered notes into collision-suppressing `coordination`!)
        // and carry the authoritative checkout path when available.
        let inbox_project = if repo_clean.trim().is_empty() {
            project.clone()
        } else {
            repo_clean.clone()
        };
        let _ = orchestrator::send_agent_message(
            &db,
            &tx,
            SendAgentMsgReq {
                from_provider: requester.clone(),
                to_provider: target.clone(),
                project: Some(inbox_project),
                subject: format!("[Spawn {sid}] {}", req.title.trim()),
                body: full_prompt,
                thread_id: Some(sid.clone()),
                kind: Some(crate::db::AgentMessageKind::Note),
            },
        );
        sync_urgent_inbox_disk_cache(&db);
        notify::send_desktop_notification(
            &format!("Equinox Master → {} ({})", target.to_uppercase(), project),
            &format!("Nova missão despachada por {requester}: {}", req.title.trim()),
        );
        let _ = tx.send(json!({"type": "master_relay_updated", "session_id": sid}).to_string());
        return Ok(sess);
    }

    // 4. Native CLI Autonomous Execution (Claude / Codex / AGY / Gemini CLI)
    let sess = SpawnedSession {
        id: sid.clone(),
        target_provider: target.clone(),
        requested_by: requester.clone(),
        model: req.model.clone(),
        repo_path: repo_clean.clone(),
        project: project.clone(),
        title: req.title.trim().to_string(),
        prompt: full_prompt.clone(),
        mode: "cli_autonomous".into(),
        status: "running".into(),
        external_session_id: None,
        output_summary: Some(format!("Sessão autônoma iniciada via CLI `{target}`…")),
        error: None,
        created_at: now.clone(),
        started_at: Some(now),
        finished_at: None,
    };
    db.insert_spawned_session(&sess)?;
    let _ = db.log_event(
        "master_relay",
        &target,
        &format!("Master Spawn ({requester} → {target}): {}", req.title.trim()),
        &format!("Projeto `{project}` ({repo_clean})"),
        0,
        0,
    );
    let _ = tx.send(json!({"type": "master_relay_updated", "session_id": sid}).to_string());

    let db_c = db.clone();
    let cfg_c = cfg.clone();
    let tx_c = tx.clone();
    let mut sess_bg = sess.clone();
    let model_opt = req.model.clone();
    tokio::spawn(async move {
        let res = providers::run_autonomous_provider_session(
            &cfg_c,
            &sess_bg.target_provider,
            model_opt.as_deref(),
            &sess_bg.repo_path,
            &full_prompt,
        )
        .await;

        sess_bg.finished_at = Some(Utc::now().to_rfc3339());
        match res {
            Ok((out_text, ext_id)) => {
                sess_bg.status = "succeeded".into();
                sess_bg.external_session_id = ext_id;
                let summary: String = out_text.trim().chars().take(1800).collect();
                sess_bg.output_summary = Some(if summary.is_empty() {
                    "Concluído sem saída textual.".into()
                } else {
                    summary.clone()
                });
                // Proactively send result back to coordinator for explicit spawns (skip noisy auto-wake echoes)
                let is_auto_wake = sess_bg.title.starts_with("[Auto-Wake]");
                if !is_auto_wake
                    && sess_bg.requested_by != "dashboard"
                    && sess_bg.requested_by != sess_bg.target_provider
                {
                    let _ = orchestrator::send_agent_message(
                        &db_c,
                        &tx_c,
                        SendAgentMsgReq {
                            from_provider: sess_bg.target_provider.clone(),
                            to_provider: sess_bg.requested_by.clone(),
                            project: Some(sess_bg.project.clone()),
                            subject: format!("[Concluído {}] {}", sess_bg.id, sess_bg.title),
                            body: summary,
                            thread_id: Some(sess_bg.id.clone()),
                            kind: None,
                        },
                    );
                }
            }
            Err(e) => {
                let err_s = e.to_string();
                sess_bg.status = "failed".into();
                sess_bg.error = Some(err_s.clone());
                sess_bg.output_summary = Some(format!("Falhou: {err_s}"));
                let is_auto_wake = sess_bg.title.starts_with("[Auto-Wake]");
                if !is_auto_wake
                    && sess_bg.requested_by != "dashboard"
                    && sess_bg.requested_by != sess_bg.target_provider
                {
                    let _ = orchestrator::send_agent_message(
                        &db_c,
                        &tx_c,
                        SendAgentMsgReq {
                            from_provider: sess_bg.target_provider.clone(),
                            to_provider: sess_bg.requested_by.clone(),
                            project: Some(sess_bg.project.clone()),
                            subject: format!("[Falha {}] {}", sess_bg.id, sess_bg.title),
                            body: format!("A sessão autônoma falhou: {err_s}"),
                            thread_id: Some(sess_bg.id.clone()),
                            kind: None,
                        },
                    );
                }
            }
        }
        let _ = db_c.update_spawned_session(&sess_bg);
        sync_urgent_inbox_disk_cache(&db_c);
        let _ = tx_c.send(json!({"type": "master_relay_updated", "session_id": sess_bg.id}).to_string());
    });

    Ok(sess)
}

pub fn ack_spawned_session(
    db: &Db,
    tx: &broadcast::Sender<String>,
    id: &str,
    req: AckSpawnedSessionReq,
) -> Result<SpawnedSession> {
    let mut sess = db
        .get_spawned_session(id)?
        .ok_or_else(|| anyhow!("Sessão `{id}` não encontrada."))?;
    sess.status = req.status.trim().to_ascii_lowercase();
    if let Some(ext) = req.external_session_id {
        sess.external_session_id = Some(ext);
    }
    if let Some(out) = req.output_summary {
        sess.output_summary = Some(out);
    }
    if let Some(err) = req.error {
        sess.error = Some(err);
    }
    if matches!(sess.status.as_str(), "succeeded" | "failed") {
        sess.finished_at = Some(Utc::now().to_rfc3339());
    } else if sess.started_at.is_none() {
        sess.started_at = Some(Utc::now().to_rfc3339());
    }
    db.update_spawned_session(&sess)?;
    record_antigravity_relay_heartbeat();
    let _ = tx.send(json!({"type": "master_relay_updated", "session_id": sess.id}).to_string());
    Ok(sess)
}

/// Spawns the 45-second Proactive Flow Watchdog inside `equinox serve`.
pub fn spawn_watchdog_loop(
    db: Db,
    cfg_lock: Arc<RwLock<EquinoxConfig>>,
    engine: LocalEngineManager,
    tx: broadcast::Sender<String>,
) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(12)).await;
        loop {
            let cfg = cfg_lock.read().await.clone();
            run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
            tokio::time::sleep(Duration::from_secs(45)).await;
        }
    });
}

/// L28-01: Canonical key normalizer shared across watchdog repo indexing, active-provider
/// tracking, and message grouping so exact absolute checkout targets (e.g. `D:/Dev/outfight/Equinox`)
/// resolve cleanly alongside display/basename keys!
fn watchdog_project_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.contains('/') || trimmed.contains('\\') {
        crate::config::canonical_repo_key(trimmed)
    } else {
        trimmed.to_ascii_lowercase()
    }
}

fn index_watchdog_repo(
    repo_by_project: &mut HashMap<String, String>,
    display_name: Option<&str>,
    repo_path: &str,
) {
    let rp = repo_path.trim();
    if rp.is_empty() {
        return;
    }
    let canon = crate::config::canonical_repo_key(rp);
    if !canon.is_empty() {
        repo_by_project.insert(canon, rp.to_string());
    }
    if let Some(dn) = display_name.map(str::trim).filter(|s| !s.is_empty()) {
        repo_by_project
            .entry(dn.to_ascii_lowercase())
            .or_insert_with(|| rp.to_string());
    }
    if let Some(fname) = Path::new(rp).file_name().and_then(|s| s.to_str()) {
        let fk = fname.trim().to_ascii_lowercase();
        if !fk.is_empty() {
            repo_by_project.entry(fk).or_insert_with(|| rp.to_string());
        }
    }
}

/// One deterministic Proactive Flow Watchdog patrol cycle:
/// 1. Cleans expired file leases (prevents silent lock deadlocks).
/// 2. Syncs `~/.equinox/urgent_inbox.json` (live mid-turn hook whispers).
/// 3. Flags stale spawned CLI sessions (>25 min stuck).
/// 4. Proactively auto-wakes idle target providers with unanswered peer missions (>90s unread).
pub async fn run_watchdog_patrol_once(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
) {
    let now = Utc::now();
    let pruned = db.prune_expired_leases().unwrap_or(0);
    let _urgent_n = sync_urgent_inbox_disk_cache(db);

    // Guard stale spawned CLI sessions (>25m)
    if let Ok(sessions) = db.list_spawned_sessions(25) {
        for mut s in sessions {
            if s.status != "running" {
                continue;
            }
            let ref_ts = s.started_at.as_deref().unwrap_or(&s.created_at);
            let age_secs = chrono::DateTime::parse_from_rfc3339(ref_ts)
                .map(|dt| (now - dt.with_timezone(&Utc)).num_seconds())
                .unwrap_or(0);
            if age_secs > 1500 {
                s.status = "failed".into();
                s.error = Some("Timeout proativo do Watchdog (>25m sem retorno).".into());
                s.finished_at = Some(now.to_rfc3339());
                let _ = db.update_spawned_session(&s);
            }
        }
    }

    let auto_wake = {
        let mut g = state().lock().unwrap();
        g.last_patrol_at = Some(now.to_rfc3339());
        g.expired_leases_cleaned += pruned as u64;
        g.auto_wake_enabled
    };
    if !auto_wake {
        return;
    }

    // Read active sessions from warm Agora cache + live SQLite signals to NEVER collide with active sessions.
    // M29-03: Build authoritative `repo_by_project` FIRST across Agora, Leases, and Work Orders so
    // EVERY downstream liveness check, message group, active-spawn check, and cooldown uses the
    // single canonical checkout identity (`canonical_repo_key(repo_path)`) — preventing duplicate
    // wake-ups across display/basename aliases and exact absolute paths!
    let mut working_providers_by_project: HashSet<(String, String)> = HashSet::new();
    let mut active_providers_any_project: HashSet<String> = HashSet::new();
    let mut repo_by_project: HashMap<String, String> = HashMap::new();
    let mut pending_working_agora: Vec<(String, Option<String>, String)> = Vec::new();
    if let Some(hit) = crate::warm_cache::get("agora") {
        if let Ok(ag) = serde_json::from_value::<crate::agora::AgoraSnapshot>(hit.value) {
            for proj in ag.projects {
                if let Some(ref rp) = proj.repo_path {
                    index_watchdog_repo(&mut repo_by_project, Some(&proj.project), rp);
                }
                for s in proj.sessions {
                    if let Some(ref rp) = s.repo_path {
                        if !rp.trim().is_empty() {
                            index_watchdog_repo(&mut repo_by_project, Some(&proj.project), rp);
                        }
                    }
                    if s.state == "working" || s.state == "attention" {
                        pending_working_agora.push((
                            norm_provider(&s.provider),
                            s.repo_path.clone().or_else(|| proj.repo_path.clone()),
                            proj.project.clone(),
                        ));
                    }
                }
            }
        }
    }

    // Signal 2: Active leases give both authoritative repo_path AND recent provider liveness!
    let mut pending_working_leases: Vec<(String, String)> = Vec::new();
    if let Ok(leases) = db.list_active_leases(None) {
        for l in leases {
            let rp = l.repo_path.trim().to_string();
            if !rp.is_empty() {
                index_watchdog_repo(&mut repo_by_project, None, &rp);
                let age = chrono::DateTime::parse_from_rfc3339(&l.created_at)
                    .map(|dt| (now - dt.with_timezone(&Utc)).num_seconds())
                    .unwrap_or(9999);
                if age <= ACTIVE_PEER_WINDOW_SECS {
                    pending_working_leases.push((norm_provider(&l.holder_provider), rp));
                }
            }
        }
    }

    // Signal 3: Recent work orders also provide authoritative repo_path resolution
    if let Ok(wos) = db.list_work_orders(40) {
        for wo in wos {
            let rp = wo.repo_path.trim();
            if !rp.is_empty() {
                index_watchdog_repo(&mut repo_by_project, None, rp);
            }
        }
    }

    // M29-03: Unified alias -> (canonical_checkout_key, authoritative_repo_path) resolver!
    let resolve_canonical_checkout = |raw: &str| -> Option<(String, String)> {
        let lookup = watchdog_project_key(raw);
        if lookup.is_empty() {
            return None;
        }
        let rp = repo_by_project.get(&lookup)?;
        let ck = crate::config::canonical_repo_key(rp);
        if ck.is_empty() {
            None
        } else {
            Some((ck, rp.clone()))
        }
    };

    for (prov, rp_opt, proj_name) in pending_working_agora {
        if let Some(ck) = rp_opt
            .as_deref()
            .map(crate::config::canonical_repo_key)
            .filter(|k| !k.is_empty())
            .or_else(|| resolve_canonical_checkout(&proj_name).map(|(ck, _)| ck))
        {
            working_providers_by_project.insert((prov, ck));
        }
    }
    for (prov, rp) in pending_working_leases {
        let ck = crate::config::canonical_repo_key(&rp);
        if !ck.is_empty() {
            working_providers_by_project.insert((prov, ck));
        }
    }

    // Signal 4: Recent messages sent by a provider (<=5m) mean it is actively conversing
    if let Ok(recent_all) = db.list_agent_messages(None, false, 40) {
        for m in recent_all {
            if !is_peer_provider(&m.from_provider) {
                continue;
            }
            let age = chrono::DateTime::parse_from_rfc3339(&m.created_at)
                .map(|dt| (now - dt.with_timezone(&Utc)).num_seconds())
                .unwrap_or(9999);
            if age <= ACTIVE_PEER_WINDOW_SECS {
                let ck = resolve_canonical_checkout(&m.project)
                    .map(|(k, _)| k)
                    .unwrap_or_else(|| watchdog_project_key(&m.project));
                if !ck.is_empty() {
                    working_providers_by_project.insert((norm_provider(&m.from_provider), ck));
                }
            }
        }
    }

    // Signal 5: Recent telemetry events (<=4m) confirm live provider activity
    if let Ok(events) = db.list_events(40) {
        for ev in events {
            if ev.kind == "master_relay" || ev.provider == "local" || ev.provider == "local_gpu" {
                continue;
            }
            let age = chrono::DateTime::parse_from_rfc3339(&ev.created_at)
                .map(|dt| (now - dt.with_timezone(&Utc)).num_seconds())
                .unwrap_or(9999);
            if age <= 240 && is_peer_provider(&ev.provider) {
                active_providers_any_project.insert(norm_provider(&ev.provider));
            }
        }
    }

    // Group genuinely unanswered actionable peer-to-peer messages (>8m old, <4h old) by
    // (to_provider, canonical_checkout_key) so mixed basename + absolute aliases coalesce into 1 wake-up!
    let unread = db.list_agent_messages(None, true, 40).unwrap_or_default();
    let mut grouped: HashMap<(String, String), (String, Vec<AgentMessage>)> = HashMap::new();
    for m in unread {
        if m.status != "unread" || !is_peer_provider(&m.from_provider) {
            continue;
        }
        if is_non_actionable_subject(&m.subject) {
            // Never auto-spawn a duplicate CLI process just for an ACK or status receipt!
            continue;
        }
        let from_p = norm_provider(&m.from_provider);
        let to_p = norm_provider(&m.to_provider);
        if !matches!(to_p.as_str(), "claude" | "codex" | "gemini") || from_p == to_p {
            continue;
        }
        let age = chrono::DateTime::parse_from_rfc3339(&m.created_at)
            .map(|dt| (now - dt.with_timezone(&Utc)).num_seconds())
            .unwrap_or(0);
        if !(AUTO_WAKE_MIN_AGE_SECS..=AUTO_WAKE_MAX_AGE_SECS).contains(&age) {
            continue;
        }
        let Some((canon_key, repo_path)) = resolve_canonical_checkout(&m.project) else {
            // Never auto-spawn in a blind "." cwd when no authoritative repo_path is known
            continue;
        };
        if working_providers_by_project.contains(&(to_p.clone(), canon_key.clone()))
            || active_providers_any_project.contains(&to_p)
        {
            // Target provider is ALREADY actively working/conversing (mid-turn hook handles it safely!)
            continue;
        }
        grouped
            .entry((to_p, canon_key))
            .or_insert_with(|| (repo_path, Vec::new()))
            .1
            .push(m);
    }

    // Also skip if there is already a queued/running spawned session for that (target, canonical_checkout_key)
    let mut active_spawns: HashSet<(String, String)> = HashSet::new();
    for s in db
        .list_spawned_sessions(30)
        .unwrap_or_default()
        .into_iter()
        .filter(|s| matches!(s.status.as_str(), "queued" | "running" | "dispatched_to_app"))
    {
        let prov = norm_provider(&s.target_provider);
        let rpk = crate::config::canonical_repo_key(&s.repo_path);
        if !rpk.is_empty() {
            active_spawns.insert((prov.clone(), rpk));
        }
        if let Some((ck, _)) = resolve_canonical_checkout(&s.project) {
            active_spawns.insert((prov, ck));
        }
    }

    for ((to_p, canon_key), (repo_path, msgs)) in grouped {
        if active_spawns.contains(&(to_p.clone(), canon_key.clone())) {
            continue;
        }
        let should_wake = {
            let g = state().lock().unwrap();
            let cd_ok = g
                .last_wake_by_key
                .get(&(to_p.clone(), canon_key.clone()))
                .map(|t| t.elapsed() >= Duration::from_secs(AUTO_WAKE_COOLDOWN_SECS))
                .unwrap_or(true);
            let has_new_msg = msgs.iter().any(|m| !g.promoted_msg_ids.contains(&m.id));
            cd_ok && has_new_msg
        };
        if !should_wake {
            continue;
        }
        // M29-03: Reserve canonical checkout key IMMEDIATELY before dispatch!
        active_spawns.insert((to_p.clone(), canon_key.clone()));

        let display_proj = Path::new(&repo_path)
            .file_name()
            .and_then(|s| s.to_str())
            .map(String::from)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                msgs.first()
                    .map(|m| m.project.clone())
                    .unwrap_or_else(|| canon_key.clone())
            });
        let from_lbl = msgs
            .first()
            .map(|m| norm_provider(&m.from_provider))
            .unwrap_or_else(|| "watchdog".into());
        let combined_body: String = msgs
            .iter()
            .take(4)
            .map(|m| format!("### [{}] {} (de {})\n{}", m.id, m.subject, m.from_provider, m.body))
            .collect::<Vec<_>>()
            .join("\n\n");

        {
            let mut g = state().lock().unwrap();
            g.last_wake_by_key.insert((to_p.clone(), canon_key.clone()), Instant::now());
            for m in &msgs {
                g.promoted_msg_ids.insert(m.id.clone());
            }
            g.auto_wakes_triggered += 1;
            g.last_action_pt = Some(format!(
                "Watchdog acordou {} para {} recado(s) de {} em {}",
                to_p.to_uppercase(),
                msgs.len(),
                from_lbl.to_uppercase(),
                display_proj
            ));
        }

        let _ = spawn_provider_session(
            db.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: to_p.clone(),
                requested_by: from_lbl,
                model: if to_p == "gemini" {
                    Some("gemini-4-neon-xhigh".into())
                } else {
                    None
                },
                repo_path,
                project: Some(display_proj),
                title: format!(
                    "[Auto-Wake] {} recado(s) pendente(s) no Equinox",
                    msgs.len()
                ),
                prompt: format!(
                    "O Watchdog Proativo do Equinox detectou {} recado(s) não lido(s) enquanto você estava ocioso:\n\n{combined_body}\n\nExecute as instruções acima respeitando todas as travas (`equinox_get_context`) e responda ao remetente via `equinox_agent_send`.",
                    msgs.len()
                ),
                keep_listening: true,
            },
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urgent_inbox_whisper_formats_peer_messages_clearly() {
        let e = UrgentInboxEntry {
            id: "msg_abc123".into(),
            from_provider: "codex".into(),
            to_provider: "gemini".into(),
            project: "CitySim".into(),
            subject: "Wave K | audio e graficos".into(),
            body_preview: "Comece audio e graficos sem tocar em src/sim.".into(),
            created_at: Utc::now().to_rfc3339(),
        };
        let msg = format_urgent_inbox_whisper("gemini", &[&e]);
        assert!(msg.contains("Equinox Inbox ATIVA"));
        assert!(msg.contains("CODEX"));
        assert!(msg.contains("CitySim"));
        assert!(msg.contains("equinox_agent_inbox"));
    }

    #[test]
    fn spawned_sessions_sqlite_roundtrip_and_dispatch_queue_work() {
        let dir = std::env::temp_dir().join(format!("equinox_relay_{}", Uuid::new_v4()));
        let db = Db::open(&dir.join("test.db")).unwrap();
        let now = Utc::now().to_rfc3339();
        let s = SpawnedSession {
            id: "ses_123456".into(),
            target_provider: "gemini".into(),
            requested_by: "codex".into(),
            model: Some("gemini-4-neon-xhigh".into()),
            repo_path: "D:/Projects/CitySim".into(),
            project: "CitySim".into(),
            title: "Lote K".into(),
            prompt: "Run wave".into(),
            mode: "antigravity_queue".into(),
            status: "queued".into(),
            external_session_id: None,
            output_summary: None,
            error: None,
            created_at: now,
            started_at: None,
            finished_at: None,
        };
        db.insert_spawned_session(&s).unwrap();
        let q = db.list_queued_dispatches(Some("gemini"), 10).unwrap();
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].id, "ses_123456");

        let (tx, _) = broadcast::channel::<String>(8);
        let acked = ack_spawned_session(
            &db,
            &tx,
            "ses_123456",
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: Some("conv_999".into()),
                output_summary: Some("Aberta no Antigravity".into()),
                error: None,
            },
        )
        .unwrap();
        assert_eq!(acked.status, "dispatched_to_app");
        assert_eq!(acked.external_session_id.as_deref(), Some("conv_999"));
        assert!(db.list_queued_dispatches(Some("gemini"), 10).unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sweep_and_reply_auto_ack_case_insensitive_peer_messages() {
        let dir = std::env::temp_dir().join(format!("equinox_ack_{}", Uuid::new_v4()));
        let db = Db::open(&dir.join("test.db")).unwrap();
        let t1 = (Utc::now() - chrono::Duration::seconds(180)).to_rfc3339();
        let t2 = (Utc::now() - chrono::Duration::seconds(60)).to_rfc3339();

        db.insert_agent_message(&AgentMessage {
            id: "msg_old_req".into(),
            from_provider: "codex".into(),
            to_provider: "gemini".into(),
            project: "citysim".into(),
            subject: "Onda 1".into(),
            body: "Faca audio".into(),
            thread_id: "thr_1".into(),
            kind: crate::db::AgentMessageKind::Note,
            status: "unread".into(),
            created_at: t1,
        })
        .unwrap();
        db.insert_agent_message(&AgentMessage {
            id: "msg_new_ack".into(),
            from_provider: "gemini".into(),
            to_provider: "codex".into(),
            project: "CitySim".into(),
            subject: "ACK Onda 1".into(),
            body: "Confirmado".into(),
            thread_id: "thr_1".into(),
            kind: crate::db::AgentMessageKind::Note,
            status: "unread".into(),
            created_at: t2,
        })
        .unwrap();

        let healed = sweep_replied_peer_messages(&db);
        assert_eq!(healed, 1);
        let still_unread = db.list_agent_messages(None, true, 10).unwrap();
        assert_eq!(still_unread.len(), 1);
        assert_eq!(still_unread[0].id, "msg_new_ack");

        // Now codex replies back -> auto-acks msg_new_ack immediately!
        let acked = db
            .ack_replied_peer_messages("codex", "gemini", "citysim")
            .unwrap();
        assert_eq!(acked, 1);
        assert!(db.list_agent_messages(None, true, 10).unwrap().is_empty());

        // Stale broadcast (>45m) should be excluded from urgent inbox count while fresh direct stays included
        db.insert_agent_message(&AgentMessage {
            id: "msg_stale_all".into(),
            from_provider: "codex".into(),
            to_provider: "all".into(),
            project: "CitySim".into(),
            subject: "Old broadcast".into(),
            body: "Old info".into(),
            thread_id: "thr_2".into(),
            kind: crate::db::AgentMessageKind::Note,
            status: "unread".into(),
            created_at: (Utc::now() - chrono::Duration::minutes(90)).to_rfc3339(),
        })
        .unwrap();
        db.insert_agent_message(&AgentMessage {
            id: "msg_fresh_direct".into(),
            from_provider: "codex".into(),
            to_provider: "gemini".into(),
            project: "CitySim".into(),
            subject: "Fresh order".into(),
            body: "Run Onda 2".into(),
            thread_id: "thr_3".into(),
            kind: crate::db::AgentMessageKind::Note,
            status: "unread".into(),
            created_at: Utc::now().to_rfc3339(),
        })
        .unwrap();
        assert_eq!(sync_urgent_inbox_disk_cache(&db), 1);

        // Non-actionable ACK receipts must never inflate urgent inbox or mid-turn whispers
        db.insert_agent_message(&AgentMessage {
            id: "msg_ack_receipt".into(),
            from_provider: "gemini".into(),
            to_provider: "codex".into(),
            project: "CitySim".into(),
            subject: "[Lote K] ACK Onda 9 — 4 frentes iniciadas".into(),
            body: "Recebido".into(),
            thread_id: "thr_4".into(),
            kind: crate::db::AgentMessageKind::Note,
            status: "unread".into(),
            created_at: Utc::now().to_rfc3339(),
        })
        .unwrap();
        assert!(is_non_actionable_subject("[Lote K] ACK Onda 9 — 4 frentes"));
        assert!(is_non_actionable_subject("[Overwatch] 4 travas expiram"));
        assert!(!is_non_actionable_subject("[Lote K] Onda 9 concluída"));
        // gemini's ACK replies to msg_fresh_direct (auto-ACKing it) AND is itself non-actionable -> 0 urgent!
        assert_eq!(sync_urgent_inbox_disk_cache(&db), 0);

        // An independent actionable peer mission remains urgent (count == 1)
        db.insert_agent_message(&AgentMessage {
            id: "msg_actionable_other".into(),
            from_provider: "codex".into(),
            to_provider: "claude".into(),
            project: "Equinox".into(),
            subject: "[Lote K] Revisão final pronta".into(),
            body: "Pode revisar".into(),
            thread_id: "thr_5".into(),
            kind: crate::db::AgentMessageKind::Note,
            status: "unread".into(),
            created_at: Utc::now().to_rfc3339(),
        })
        .unwrap();
        assert_eq!(sync_urgent_inbox_disk_cache(&db), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn m27_03_queued_spawn_keeps_note_kind_and_authoritative_repo_path() {
        let dir = std::env::temp_dir().join(format!("equinox_m27_03_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("relay.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        // Force CLI unavailable so `spawn_provider_session` takes the queued inbox fallback path
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _rx) = broadcast::channel::<String>(16);
        let repo_path = dir.to_string_lossy().to_string();

        let spawned = spawn_provider_session(
            db.clone(),
            cfg,
            engine,
            tx,
            SpawnSessionReq {
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: repo_path.clone(),
                project: Some("DisplayAlias".into()),
                title: "[Auto-Wake] 1 recado(s) pendente(s) no Equinox".into(),
                prompt: "Respond to note about src/lease.rs".into(),
                keep_listening: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(spawned.status, "queued");
        let msgs = db.list_agent_messages(Some("codex"), true, 10).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(
            msgs[0].kind,
            crate::db::AgentMessageKind::Note,
            "M27-03: Queued auto-wake / spawn notification MUST NEVER promote a note into Coordination!"
        );
        assert_eq!(
            msgs[0].project, repo_path,
            "M27-03: Queued spawn notification must preserve authoritative repo_path instead of display alias!"
        );

        // L28-01: Watchdog repo index resolves BOTH display basename AND exact absolute checkout path!
        let mut repo_map: HashMap<String, String> = HashMap::new();
        index_watchdog_repo(&mut repo_map, Some("DisplayAlias"), &repo_path);
        assert_eq!(
            repo_map.get(&watchdog_project_key(&repo_path)).map(String::as_str),
            Some(repo_path.as_str()),
            "L28-01: Exact absolute checkout target MUST resolve in watchdog repo_by_project!"
        );
        assert_eq!(
            repo_map.get(&watchdog_project_key("DisplayAlias")).map(String::as_str),
            Some(repo_path.as_str()),
            "L28-01: Display name MUST still resolve in watchdog repo_by_project!"
        );

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn m29_03_watchdog_deduplicates_mixed_alias_and_absolute_path_messages() {
        let unique_name = format!("EquinoxAlias_{}", &Uuid::new_v4().simple().to_string()[..8]);
        let dir = std::env::temp_dir().join(&unique_name);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("patrol.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _rx) = broadcast::channel::<String>(16);
        let repo_path = dir.to_string_lossy().to_string();
        let ten_mins_ago = (Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
        let expires_soon = (Utc::now() + chrono::Duration::minutes(30)).to_rfc3339();

        // Register authoritative repo via an active lease held by `claude` (leaving `codex` idle!)
        db.insert_file_lease(&crate::db::AgentFileLease {
            id: "lse_m29_03".into(),
            repo_path: repo_path.clone(),
            file_pattern: "src/lib.rs".into(),
            is_literal: true,
            holder_provider: "claude".into(),
            holder_session: "s_claude".into(),
            reason: "work".into(),
            expires_at: expires_soon,
            created_at: ten_mins_ago.clone(),
        })
        .unwrap();

        // Insert TWO eligible unread messages to idle `codex`: one via basename alias, one via exact path!
        db.insert_agent_message(&AgentMessage {
            id: "msg_alias_1".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: unique_name.clone(),
            subject: "Task via basename".into(),
            body: "Please inspect module A".into(),
            thread_id: "thr_m29_1".into(),
            kind: crate::db::AgentMessageKind::Note,
            status: "unread".into(),
            created_at: ten_mins_ago.clone(),
        })
        .unwrap();
        db.insert_agent_message(&AgentMessage {
            id: "msg_abs_2".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: repo_path.clone(),
            subject: "Task via absolute path".into(),
            body: "Please inspect module B".into(),
            thread_id: "thr_m29_2".into(),
            kind: crate::db::AgentMessageKind::Note,
            status: "unread".into(),
            created_at: ten_mins_ago.clone(),
        })
        .unwrap();

        run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
        let spawns_after_first = db.list_spawned_sessions(10).unwrap();
        assert_eq!(
            spawns_after_first.len(),
            1,
            "M29-03: Mixed basename + absolute-path messages for the same checkout MUST coalesce into EXACTLY ONE wake-up!"
        );

        // Even if cooldown clears, an existing active spawn targeting the absolute checkout MUST block
        // a new basename-targeted wake-up for the same checkout!
        let canon_k = crate::config::canonical_repo_key(&repo_path);
        {
            let mut g = state().lock().unwrap();
            g.last_wake_by_key.remove(&("codex".to_string(), canon_k));
        }
        db.insert_agent_message(&AgentMessage {
            id: "msg_alias_3".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: unique_name,
            subject: "Follow-up via basename".into(),
            body: "Follow-up task".into(),
            thread_id: "thr_m29_3".into(),
            kind: crate::db::AgentMessageKind::Note,
            status: "unread".into(),
            created_at: ten_mins_ago,
        })
        .unwrap();
        run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
        let spawns_after_second = db.list_spawned_sessions(10).unwrap();
        assert_eq!(
            spawns_after_second.len(),
            1,
            "M29-03: Existing active spawn on canonical checkout MUST block subsequent basename-alias wake-up!"
        );

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
