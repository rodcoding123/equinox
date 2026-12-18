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
    /// M30-03 + M30-04: Exact inbox message IDs included in this spawned session's prompt so
    /// replies acknowledge ONLY those delivered messages (never unrelated repos or overflow!).
    #[serde(default)]
    pub delivered_msg_ids: Vec<String>,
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
    last_wake_by_key: HashMap<(String, String), Instant>, // (to_provider, canonical_checkout_key) -> when
    /// M30-05: Shared cross-patrol in-flight reservation set preventing concurrent patrols from
    /// double-spawning the same `(to_provider, canonical_checkout_key)` pair!
    in_flight_wake_keys: HashSet<(String, String)>,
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
            in_flight_wake_keys: HashSet::new(),
            promoted_msg_ids: HashSet::new(),
        }
    }
}

struct WakeReservationGuard {
    key: Option<(String, String)>,
}

impl WakeReservationGuard {
    fn new(key: (String, String)) -> Self {
        Self { key: Some(key) }
    }

    fn disarm(&mut self) {
        self.key = None;
    }
}

impl Drop for WakeReservationGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            if let Ok(mut g) = state().lock() {
                g.in_flight_wake_keys.remove(&key);
            }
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

fn sweep_project_key(raw: &str) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }
    if raw.contains('/') || raw.contains('\\') {
        format!("path:{}", crate::config::canonical_repo_key(raw))
    } else {
        format!("name:{}", raw.trim().to_ascii_lowercase())
    }
}

/// Marks any unread peer message as `read` if the recipient ALREADY sent a newer message back
/// to the sender on the same canonical project identity (or referencing the exact spawned session
/// that delivered the message). Never treats `global` as a cross-project wildcard.
pub fn sweep_replied_peer_messages(db: &Db) -> usize {
    let all_msgs = match db.list_agent_messages(None, false, 80) {
        Ok(m) => m,
        Err(_) => return 0,
    };
    let mut latest_reply_by_proj: HashMap<(String, String, String), chrono::DateTime<Utc>> = HashMap::new();
    let mut latest_reply_by_msg_id: HashMap<(String, String, String), chrono::DateTime<Utc>> = HashMap::new();
    for m in &all_msgs {
        if !is_peer_provider(&m.from_provider) {
            continue;
        }
        let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&m.created_at) else {
            continue;
        };
        let dt_utc = dt.with_timezone(&Utc);
        let from_p = norm_provider(&m.from_provider);
        let to_p = norm_provider(&m.to_provider);

        // If this reply targets a spawned session with explicit `delivered_msg_ids`, scope the
        // sweep ONLY to those specific delivered messages (leaving overflow/other checkouts untouched).
        let mut scoped_to_delivered = false;
        if !m.thread_id.trim().is_empty() {
            if let Ok(Some(sess)) = db.get_spawned_session(&m.thread_id) {
                if !sess.delivered_msg_ids.is_empty()
                    && norm_provider(&sess.target_provider) == from_p
                {
                    scoped_to_delivered = true;
                    for mid in sess.delivered_msg_ids {
                        latest_reply_by_msg_id
                            .entry((from_p.clone(), to_p.clone(), mid))
                            .and_modify(|cur| {
                                if dt_utc > *cur {
                                    *cur = dt_utc;
                                }
                            })
                            .or_insert(dt_utc);
                    }
                }
            }
        }
        if !scoped_to_delivered {
            let pk = sweep_project_key(&m.project);
            if !pk.is_empty() {
                latest_reply_by_proj
                    .entry((from_p, to_p, pk))
                    .and_modify(|cur| {
                        if dt_utc > *cur {
                            *cur = dt_utc;
                        }
                    })
                    .or_insert(dt_utc);
            }
        }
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
        let pk = sweep_project_key(&m.project);
        let replied_by_id = latest_reply_by_msg_id
            .get(&(to_p.clone(), from_p.clone(), m.id.clone()))
            .map(|r| *r > dt_utc)
            .unwrap_or(false);
        let replied_by_proj = !pk.is_empty()
            && latest_reply_by_proj
                .get(&(to_p, from_p, pk))
                .map(|r| *r > dt_utc)
                .unwrap_or(false);
        if replied_by_id || replied_by_proj {
            if db.mark_agent_message_status(&m.id, "read").unwrap_or(false) {
                healed += 1;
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
    let pending_dispatch_count = db
        .list_active_spawned_sessions()
        .unwrap_or_default()
        .iter()
        .filter(|s| s.status == "queued")
        .count();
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

    // Preserve native POSIX path bytes (including trailing whitespace); trim only non-POSIX paths.
    let repo_clean = if req.repo_path.starts_with('/') {
        req.repo_path.clone()
    } else {
        req.repo_path.trim().to_string()
    };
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
    // M30-03: Separate human display label (`project`) from authoritative checkout-qualified
    // reply routing (`reply_project`) so checkouts like `/repos/global` or `/repos/App` NEVER
    // emit bare `project="global"` or `project="App"` in generated `equinox_agent_send` instructions!
    let reply_project = if !repo_clean.trim().is_empty() {
        repo_clean.clone()
    } else {
        project.clone()
    };
    let requester = norm_provider(&req.requested_by);
    let now = Utc::now().to_rfc3339();
    let sid = format!("ses_{}", &Uuid::new_v4().simple().to_string()[..10]);
    let reply_to = if requester == "dashboard" {
        "all"
    } else {
        requester.as_str()
    };

    let full_prompt = if req.keep_listening {
        format!(
            "{}\n\n[Equinox Master Relay]\n- Projeto: `{}` (`{}`)\n- Solicitado por: `{}` (sessão `{}`)\n- Antes de editar arquivos, reserve-os com `equinox_lease_files` e reporte progresso/conclusão via `equinox_agent_send(from_provider=\"{}\", to_provider=\"{}\", project=\"{}\", thread_id=\"{}\", ...)`.\n- Se estiver no Antigravity e precisar manter o turno ativo durante a madrugada, arme `schedule(CronExpression=\"*/4 * * * *\", ...)` para continuar lendo `equinox_agent_inbox(provider=\"gemini\", unread_only=true)`.",
            req.prompt.trim(),
            project,
            repo_clean,
            requester,
            sid,
            target,
            reply_to,
            reply_project,
            sid
        )
    } else {
        format!(
            "{}\n\n[Equinox Master Relay] Projeto: `{}` (`{}`). Ao concluir ou bloquear, reporte via `equinox_agent_send(from_provider=\"{}\", to_provider=\"{}\", project=\"{}\", thread_id=\"{}\")`.",
            req.prompt.trim(),
            project,
            repo_clean,
            target,
            reply_to,
            reply_project,
            sid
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
            delivered_msg_ids: req.delivered_msg_ids.clone(),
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
            delivered_msg_ids: req.delivered_msg_ids.clone(),
        };
        db.insert_spawned_session(&sess)?;
        // M27-03 + M30-03: Queued spawn & automatic wake-up inbox notifications MUST stay `note`
        // (never implicitly promoting ordinary notes into collision-suppressing `coordination`!)
        // and carry the authoritative checkout-qualified `reply_project`.
        let _ = orchestrator::send_agent_message(
            &db,
            &tx,
            SendAgentMsgReq {
                from_provider: requester.clone(),
                to_provider: target.clone(),
                project: Some(reply_project.clone()),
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
        delivered_msg_ids: req.delivered_msg_ids.clone(),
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
                    let completion_project = if !sess_bg.repo_path.trim().is_empty() {
                        sess_bg.repo_path.clone()
                    } else {
                        sess_bg.project.clone()
                    };
                    let _ = orchestrator::send_agent_message(
                        &db_c,
                        &tx_c,
                        SendAgentMsgReq {
                            from_provider: sess_bg.target_provider.clone(),
                            to_provider: sess_bg.requested_by.clone(),
                            project: Some(completion_project),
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
                    let failure_project = if !sess_bg.repo_path.trim().is_empty() {
                        sess_bg.repo_path.clone()
                    } else {
                        sess_bg.project.clone()
                    };
                    let _ = orchestrator::send_agent_message(
                        &db_c,
                        &tx_c,
                        SendAgentMsgReq {
                            from_provider: sess_bg.target_provider.clone(),
                            to_provider: sess_bg.requested_by.clone(),
                            project: Some(failure_project),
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

/// M30-02: Explicit alias resolution table separating exact canonical checkout paths from
/// human display/basename aliases, explicitly flagging colliding aliases as `Ambiguous` instead
/// of silently guessing via first-writer-wins!
#[derive(Debug, Clone, PartialEq, Eq)]
enum WatchdogAliasTarget {
    Unique { canon_key: String, repo_path: String },
    Ambiguous,
}

#[derive(Debug, Default)]
struct WatchdogRepoIndex {
    exact_by_canon: HashMap<String, String>,
    alias_by_name: HashMap<String, WatchdogAliasTarget>,
}

impl WatchdogRepoIndex {
    fn insert_alias(&mut self, raw_alias: &str, canon_key: &str, repo_path: &str) {
        let key = raw_alias.trim().to_ascii_lowercase();
        if key.is_empty() || key.contains('/') || key.contains('\\') {
            return;
        }
        match self.alias_by_name.get(&key) {
            None => {
                self.alias_by_name.insert(
                    key,
                    WatchdogAliasTarget::Unique {
                        canon_key: canon_key.to_string(),
                        repo_path: repo_path.to_string(),
                    },
                );
            }
            Some(WatchdogAliasTarget::Unique { canon_key: existing_ck, .. }) => {
                if existing_ck != canon_key {
                    self.alias_by_name.insert(key, WatchdogAliasTarget::Ambiguous);
                }
            }
            Some(WatchdogAliasTarget::Ambiguous) => {}
        }
    }

    fn index_repo(&mut self, display_name: Option<&str>, repo_path: &str) {
        if repo_path.trim().is_empty() {
            return;
        }
        let canon = crate::config::canonical_repo_key(repo_path);
        if canon.is_empty() {
            return;
        }
        self.exact_by_canon
            .entry(canon.clone())
            .or_insert_with(|| repo_path.to_string());
        if let Some(dn) = display_name.map(str::trim).filter(|s| !s.is_empty()) {
            self.insert_alias(dn, &canon, repo_path);
        }
        if let Some(fname) = Path::new(repo_path).file_name().and_then(|s| s.to_str()) {
            self.insert_alias(fname, &canon, repo_path);
        }
    }

    /// Resolves an exact checkout path OR unambiguous display/basename alias into
    /// `(canonical_checkout_key, authoritative_repo_path)`. Returns `None` for unknown or `Ambiguous`
    /// aliases so autonomous dispatch NEVER routes to an arbitrary checkout!
    fn resolve(&self, raw: &str) -> Option<(String, String)> {
        if raw.trim().is_empty() {
            return None;
        }
        if raw.contains('/') || raw.contains('\\') {
            let ck = crate::config::canonical_repo_key(raw);
            if ck.is_empty() {
                return None;
            }
            let rp = self.exact_by_canon.get(&ck)?;
            Some((ck, rp.clone()))
        } else {
            let key = raw.trim().to_ascii_lowercase();
            match self.alias_by_name.get(&key) {
                Some(WatchdogAliasTarget::Unique { canon_key, repo_path }) => {
                    Some((canon_key.clone(), repo_path.clone()))
                }
                Some(WatchdogAliasTarget::Ambiguous) | None => None,
            }
        }
    }
}

fn collect_active_spawn_keys(
    db: &Db,
    repo_index: &WatchdogRepoIndex,
) -> HashSet<(String, String)> {
    let mut active_spawns: HashSet<(String, String)> = HashSet::new();
    for s in db.list_active_spawned_sessions().unwrap_or_default() {
        let prov = norm_provider(&s.target_provider);
        let rpk = crate::config::canonical_repo_key(&s.repo_path);
        if !rpk.is_empty() {
            // M30-02: When an active spawn carries an authoritative repo_path, use THAT identity
            // exclusively so a shared display basename (e.g. `App`) NEVER blocks a sibling checkout!
            active_spawns.insert((prov, rpk));
        } else if let Some((ck, _)) = repo_index.resolve(&s.project) {
            active_spawns.insert((prov, ck));
        }
    }
    active_spawns
}

/// One deterministic Proactive Flow Watchdog patrol cycle:
/// 1. Cleans expired file leases (prevents silent lock deadlocks).
/// 2. Syncs `~/.equinox/urgent_inbox.json` (live mid-turn hook whispers).
/// 3. Flags stale spawned CLI sessions (>25 min stuck) across ALL active rows.
/// 4. Proactively auto-wakes idle target providers with unanswered peer missions (>8m unread),
///    atomically reserving `(to_provider, canonical_checkout_key)` across concurrent patrols.
pub async fn run_watchdog_patrol_once(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
) {
    let now = Utc::now();
    let pruned = db.prune_expired_leases().unwrap_or(0);
    let _urgent_n = sync_urgent_inbox_disk_cache(db);

    // M30-06: Guard stale active spawned CLI sessions (>25m) using the indexed active-status query
    // rather than a capped recent-history slice!
    if let Ok(sessions) = db.list_active_spawned_sessions() {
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
    // M29-03 + M30-02 + M30-06: Build authoritative `WatchdogRepoIndex` FIRST across Agora, Leases,
    // Work Orders, and ALL active spawned sessions so colliding basenames are explicitly flagged
    // `Ambiguous` and unambiguous aliases resolve to a single canonical checkout identity!
    let mut working_providers_by_project: HashSet<(String, String)> = HashSet::new();
    let mut active_providers_any_project: HashSet<String> = HashSet::new();
    let mut repo_index = WatchdogRepoIndex::default();
    let mut pending_working_agora: Vec<(String, Option<String>, String)> = Vec::new();
    if let Some(hit) = crate::warm_cache::get("agora") {
        if let Ok(ag) = serde_json::from_value::<crate::agora::AgoraSnapshot>(hit.value) {
            for proj in ag.projects {
                if let Some(ref rp) = proj.repo_path {
                    repo_index.index_repo(Some(&proj.project), rp);
                }
                for s in proj.sessions {
                    if let Some(ref rp) = s.repo_path {
                        if !rp.trim().is_empty() {
                            repo_index.index_repo(Some(&proj.project), rp);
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
            if !l.repo_path.trim().is_empty() {
                repo_index.index_repo(None, &l.repo_path);
                let age = chrono::DateTime::parse_from_rfc3339(&l.created_at)
                    .map(|dt| (now - dt.with_timezone(&Utc)).num_seconds())
                    .unwrap_or(9999);
                if age <= ACTIVE_PEER_WINDOW_SECS {
                    pending_working_leases.push((norm_provider(&l.holder_provider), l.repo_path));
                }
            }
        }
    }

    // Signal 3: Recent work orders and ALL active spawned sessions contribute authoritative repos
    if let Ok(wos) = db.list_work_orders(40) {
        for wo in wos {
            if !wo.repo_path.trim().is_empty() {
                repo_index.index_repo(None, &wo.repo_path);
            }
        }
    }
    if let Ok(active_sessions_for_index) = db.list_active_spawned_sessions() {
        for s in active_sessions_for_index {
            if !s.repo_path.trim().is_empty() {
                repo_index.index_repo(Some(&s.project), &s.repo_path);
            }
        }
    }

    for (prov, rp_opt, proj_name) in pending_working_agora {
        if let Some(ck) = rp_opt
            .as_deref()
            .map(crate::config::canonical_repo_key)
            .filter(|k| !k.is_empty())
            .or_else(|| repo_index.resolve(&proj_name).map(|(ck, _)| ck))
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

    // Signal 4: Recent messages sent by a provider (<=8m) mean it is actively conversing
    if let Ok(recent_all) = db.list_agent_messages(None, false, 40) {
        for m in recent_all {
            if !is_peer_provider(&m.from_provider) {
                continue;
            }
            let age = chrono::DateTime::parse_from_rfc3339(&m.created_at)
                .map(|dt| (now - dt.with_timezone(&Utc)).num_seconds())
                .unwrap_or(9999);
            if age <= ACTIVE_PEER_WINDOW_SECS {
                if let Some((ck, _)) = repo_index.resolve(&m.project) {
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
    // (to_provider, canonical_checkout_key) so mixed unambiguous basename + absolute aliases
    // coalesce into 1 wake-up while ambiguous aliases are safely declined!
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
        let Some((canon_key, repo_path)) = repo_index.resolve(&m.project) else {
            // Never auto-spawn in a blind "." cwd or through an Ambiguous basename alias!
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

    // M30-06 + M30-02: Query ALL active spawned sessions directly in SQLite (no 30-row cap!)
    // using authoritative `repo_path` exclusively when present.
    let active_spawns = collect_active_spawn_keys(db, &repo_index);

    for ((to_p, canon_key), (repo_path, msgs)) in grouped {
        let wake_key = (to_p.clone(), canon_key.clone());
        if active_spawns.contains(&wake_key) {
            continue;
        }

        // M30-05 + M30-04: Atomically check cooldown + cross-patrol in-flight reservation AND
        // select ONLY the unpromoted batch (up to 4) that will ACTUALLY be included in the prompt!
        let reserved_batch: Option<Vec<AgentMessage>> = {
            let mut g = state().lock().unwrap();
            let cd_ok = g
                .last_wake_by_key
                .get(&wake_key)
                .map(|t| t.elapsed() >= Duration::from_secs(AUTO_WAKE_COOLDOWN_SECS))
                .unwrap_or(true);
            let not_in_flight = !g.in_flight_wake_keys.contains(&wake_key);
            if !cd_ok || !not_in_flight {
                None
            } else {
                let mut unpromoted: Vec<AgentMessage> = msgs
                    .into_iter()
                    .filter(|m| !g.promoted_msg_ids.contains(&m.id))
                    .collect();
                unpromoted.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
                let batch: Vec<AgentMessage> = unpromoted.into_iter().take(4).collect();
                if batch.is_empty() {
                    None
                } else {
                    g.in_flight_wake_keys.insert(wake_key.clone());
                    Some(batch)
                }
            }
        };
        let Some(delivered_msgs) = reserved_batch else {
            continue;
        };
        // RAII guard ensures `in_flight_wake_keys` ALWAYS rolls back on error, early continue, or drop!
        let mut reservation_guard = WakeReservationGuard::new(wake_key.clone());

        // Re-check live SQLite active spawns after acquiring the shared reservation (closes races
        // with external manual `spawn_provider_session` calls arriving mid-patrol!).
        if collect_active_spawn_keys(db, &repo_index).contains(&wake_key) {
            continue;
        }

        let display_proj = Path::new(&repo_path)
            .file_name()
            .and_then(|s| s.to_str())
            .map(String::from)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                delivered_msgs
                    .first()
                    .map(|m| m.project.clone())
                    .unwrap_or_else(|| canon_key.clone())
            });
        let from_lbl = delivered_msgs
            .first()
            .map(|m| norm_provider(&m.from_provider))
            .unwrap_or_else(|| "watchdog".into());
        let delivered_ids: Vec<String> = delivered_msgs.iter().map(|m| m.id.clone()).collect();
        let combined_body: String = delivered_msgs
            .iter()
            .map(|m| format!("### [{}] {} (de {})\n{}", m.id, m.subject, m.from_provider, m.body))
            .collect::<Vec<_>>()
            .join("\n\n");

        let dispatch_res = spawn_provider_session(
            db.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: to_p.clone(),
                requested_by: from_lbl.clone(),
                model: if to_p == "gemini" {
                    Some("gemini-4-neon-xhigh".into())
                } else {
                    None
                },
                repo_path: repo_path.clone(),
                project: Some(display_proj.clone()),
                title: format!(
                    "[Auto-Wake] {} recado(s) pendente(s) no Equinox",
                    delivered_msgs.len()
                ),
                prompt: format!(
                    "O Watchdog Proativo do Equinox detectou {} recado(s) não lido(s) enquanto você estava ocioso:\n\n{combined_body}\n\nExecute as instruções acima respeitando todas as travas (`equinox_get_context`) e responda ao remetente via `equinox_agent_send` usando exatamente `project=\"{}\"`.",
                    delivered_msgs.len(),
                    repo_path
                ),
                keep_listening: true,
                delivered_msg_ids: delivered_ids.clone(),
            },
        )
        .await;

        // M30-04 + M30-05: Commit cooldown & promote ONLY the delivered messages AFTER successful
        // dispatch inside the same mutex acquisition that releases `in_flight_wake_keys`! On error,
        // `reservation_guard` drops and restores full retry eligibility.
        if dispatch_res.is_ok() {
            let mut g = state().lock().unwrap();
            g.last_wake_by_key.insert(wake_key.clone(), Instant::now());
            for mid in &delivered_ids {
                g.promoted_msg_ids.insert(mid.clone());
            }
            g.auto_wakes_triggered += 1;
            g.last_action_pt = Some(format!(
                "Watchdog acordou {} para {} recado(s) de {} em {}",
                to_p.to_uppercase(),
                delivered_msgs.len(),
                from_lbl.to_uppercase(),
                display_proj
            ));
            g.in_flight_wake_keys.remove(&wake_key);
            reservation_guard.disarm();
        }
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
            delivered_msg_ids: Vec::new(),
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
                delivered_msg_ids: Vec::new(),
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
        // M30-03: Generated reply instruction MUST carry the checkout-qualified path, never bare display alias!
        assert!(
            spawned.prompt.contains(&format!("project=\"{repo_path}\"")),
            "M30-03: Generated reply instructions must embed authoritative repo_path, got: {}",
            spawned.prompt
        );

        // L28-01 + M30-02: Watchdog repo index resolves BOTH unambiguous display basename AND exact path,
        // while flagging colliding basenames across two checkouts as Ambiguous!
        let mut repo_idx = WatchdogRepoIndex::default();
        repo_idx.index_repo(Some("DisplayAlias"), &repo_path);
        assert_eq!(
            repo_idx.resolve(&repo_path).map(|(_, p)| p),
            Some(repo_path.clone()),
            "L28-01: Exact absolute checkout target MUST resolve in WatchdogRepoIndex!"
        );
        assert_eq!(
            repo_idx.resolve("DisplayAlias").map(|(_, p)| p),
            Some(repo_path.clone()),
            "L28-01: Unambiguous display name MUST still resolve in WatchdogRepoIndex!"
        );

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn m29_03_and_l30_01_watchdog_deduplicates_mixed_alias_and_absolute_path_messages() {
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
        let nine_mins_ago = (Utc::now() - chrono::Duration::minutes(9)).to_rfc3339();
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
            expires_at: expires_soon.clone(),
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
            created_at: nine_mins_ago,
        })
        .unwrap();

        run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
        let spawns_after_first = db.list_spawned_sessions(10).unwrap();
        assert_eq!(
            spawns_after_first.len(),
            1,
            "M29-03: Mixed basename + absolute-path messages for the same checkout MUST coalesce into EXACTLY ONE wake-up!"
        );
        // L30-01: Assert BOTH message IDs AND bodies reached the coalesced spawn prompt, AND canonical cooldown is recorded!
        let prompt = &spawns_after_first[0].prompt;
        assert!(prompt.contains("msg_alias_1") && prompt.contains("Please inspect module A"));
        assert!(prompt.contains("msg_abs_2") && prompt.contains("Please inspect module B"));
        assert_eq!(
            spawns_after_first[0].delivered_msg_ids,
            vec!["msg_alias_1".to_string(), "msg_abs_2".to_string()]
        );
        let canon_k = crate::config::canonical_repo_key(&repo_path);
        {
            let g = state().lock().unwrap();
            assert!(
                g.last_wake_by_key.contains_key(&("codex".to_string(), canon_k.clone())),
                "L30-01: Cooldown MUST be keyed by canonical checkout key!"
            );
            assert!(
                !g.last_wake_by_key.contains_key(&("codex".to_string(), unique_name.to_ascii_lowercase())),
                "L30-01: Cooldown MUST NOT be keyed by raw display basename!"
            );
        }

        // L30-01: Independently seed a brand-new checkout with an ABSOLUTE-ONLY active spawn
        // (`project == repo_path` and `repo_path == repo_path`) and prove a basename-targeted
        // message does NOT spawn a duplicate!
        let abs_name = format!("EquinoxAbsOnly_{}", &Uuid::new_v4().simple().to_string()[..8]);
        let dir_abs = std::env::temp_dir().join(&abs_name);
        std::fs::create_dir_all(&dir_abs).unwrap();
        let db_abs = Db::open(&dir_abs.join("abs_only.db")).unwrap();
        let repo_abs = dir_abs.to_string_lossy().to_string();
        db_abs
            .insert_file_lease(&crate::db::AgentFileLease {
                id: "lse_abs_only".into(),
                repo_path: repo_abs.clone(),
                file_pattern: "src/main.rs".into(),
                is_literal: true,
                holder_provider: "claude".into(),
                holder_session: "s_claude_abs".into(),
                reason: "work".into(),
                expires_at: expires_soon,
                created_at: ten_mins_ago.clone(),
            })
            .unwrap();
        db_abs
            .insert_spawned_session(&SpawnedSession {
                id: "ses_abs_only".into(),
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: repo_abs.clone(),
                project: repo_abs.clone(),
                title: "Existing absolute-only spawn".into(),
                prompt: "Existing work".into(),
                mode: "antigravity_queue".into(),
                status: "queued".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                created_at: ten_mins_ago.clone(),
                started_at: None,
                finished_at: None,
                delivered_msg_ids: Vec::new(),
            })
            .unwrap();
        db_abs
            .insert_agent_message(&AgentMessage {
                id: "msg_abs_blocked_alias".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: abs_name,
                subject: "Task via basename while absolute-only spawn active".into(),
                body: "Should be blocked by active spawn".into(),
                thread_id: "thr_abs_only".into(),
                kind: crate::db::AgentMessageKind::Note,
                status: "unread".into(),
                created_at: ten_mins_ago,
            })
            .unwrap();
        run_watchdog_patrol_once(&db_abs, &cfg, &engine, &tx).await;
        assert_eq!(
            db_abs.list_spawned_sessions(10).unwrap().len(),
            1,
            "L30-01: Independently seeded absolute-only active spawn MUST block basename-alias wake-up!"
        );

        drop(db);
        drop(db_abs);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir_abs);
    }

    #[tokio::test]
    async fn m30_02_ambiguous_aliases_declined_and_active_spawn_uses_authoritative_repo_only() {
        let base = std::env::temp_dir().join(format!("eq_m30_02_{}", &Uuid::new_v4().simple().to_string()[..8]));
        let left_app = base.join("left").join("App");
        let right_app = base.join("right").join("App");
        std::fs::create_dir_all(&left_app).unwrap();
        std::fs::create_dir_all(&right_app).unwrap();
        let left_str = left_app.to_string_lossy().to_string();
        let right_str = right_app.to_string_lossy().to_string();
        let db = Db::open(&base.join("m30_02.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _rx) = broadcast::channel::<String>(16);
        let ten_mins_ago = (Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
        let expires_soon = (Utc::now() + chrono::Duration::minutes(30)).to_rfc3339();

        // Index BOTH `/left/App` (first) AND `/right/App` (second) via active leases
        for (id, rp) in [("lse_left", &left_str), ("lse_right", &right_str)] {
            db.insert_file_lease(&crate::db::AgentFileLease {
                id: id.into(),
                repo_path: rp.clone(),
                file_pattern: "src/lib.rs".into(),
                is_literal: true,
                holder_provider: "claude".into(),
                holder_session: "s_claude".into(),
                reason: "work".into(),
                expires_at: expires_soon.clone(),
                created_at: ten_mins_ago.clone(),
            })
            .unwrap();
        }
        // Existing active codex spawn on `/right/App` with display project `"App"`
        db.insert_spawned_session(&SpawnedSession {
            id: "ses_right_active".into(),
            target_provider: "codex".into(),
            requested_by: "claude".into(),
            model: None,
            repo_path: right_str.clone(),
            project: "App".into(),
            title: "Right App work".into(),
            prompt: "Working on right".into(),
            mode: "antigravity_queue".into(),
            status: "queued".into(),
            external_session_id: None,
            output_summary: None,
            error: None,
            created_at: ten_mins_ago.clone(),
            started_at: None,
            finished_at: None,
            delivered_msg_ids: Vec::new(),
        })
        .unwrap();

        // 1) Ambiguous basename-only message `"App"` MUST be declined (0 new spawns)
        db.insert_agent_message(&AgentMessage {
            id: "msg_ambig_app".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: "App".into(),
            subject: "Ambiguous App task".into(),
            body: "Do not guess checkout".into(),
            thread_id: "thr_ambig".into(),
            kind: crate::db::AgentMessageKind::Note,
            status: "unread".into(),
            created_at: ten_mins_ago.clone(),
        })
        .unwrap();
        run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
        assert_eq!(
            db.list_spawned_sessions(10).unwrap().len(),
            1,
            "M30-02: Ambiguous basename alias `App` MUST be declined!"
        );

        // 2) Exact message targeting `/left/App` MUST NOT be blocked by `/right/App` spawn whose display project is `"App"`!
        db.insert_agent_message(&AgentMessage {
            id: "msg_left_exact".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: left_str.clone(),
            subject: "Exact left App task".into(),
            body: "Work on left checkout".into(),
            thread_id: "thr_left".into(),
            kind: crate::db::AgentMessageKind::Note,
            status: "unread".into(),
            created_at: ten_mins_ago,
        })
        .unwrap();
        run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
        let spawns = db.list_spawned_sessions(10).unwrap();
        assert_eq!(
            spawns.len(),
            2,
            "M30-02: Active spawn on `/right/App` MUST NOT block exact wake-up for `/left/App`!"
        );
        assert!(
            spawns.iter().any(|s| s.id != "ses_right_active" && s.repo_path == left_str),
            "M30-02: New spawn must target `/left/App` explicitly!"
        );

        drop(db);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn m30_03_reply_ack_preserves_other_checkouts_and_acknowledges_exact_delivered_batch() {
        let base = std::env::temp_dir().join(format!("eq_m30_03_{}", &Uuid::new_v4().simple().to_string()[..8]));
        let global_dir = base.join("global");
        let other_dir = base.join("Other");
        std::fs::create_dir_all(&global_dir).unwrap();
        std::fs::create_dir_all(&other_dir).unwrap();
        let global_path = global_dir.to_string_lossy().to_string();
        let other_path = other_dir.to_string_lossy().to_string();
        let db = Db::open(&base.join("m30_03.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _rx) = broadcast::channel::<String>(16);
        let ten_mins_ago = (Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
        let expires_soon = (Utc::now() + chrono::Duration::minutes(30)).to_rfc3339();

        // Register checkout whose basename is literally `global`!
        db.insert_file_lease(&crate::db::AgentFileLease {
            id: "lse_global_dir".into(),
            repo_path: global_path.clone(),
            file_pattern: "lib.rs".into(),
            is_literal: true,
            holder_provider: "claude".into(),
            holder_session: "s_claude".into(),
            reason: "work".into(),
            expires_at: expires_soon,
            created_at: ten_mins_ago.clone(),
        })
        .unwrap();

        db.insert_agent_message(&AgentMessage {
            id: "msg_in_global_checkout".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: global_path.clone(),
            subject: "Task in /repos/global".into(),
            body: "Fix global checkout".into(),
            thread_id: "thr_g".into(),
            kind: crate::db::AgentMessageKind::Note,
            status: "unread".into(),
            created_at: ten_mins_ago.clone(),
        })
        .unwrap();
        db.insert_agent_message(&AgentMessage {
            id: "msg_in_other_checkout".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: other_path.clone(),
            subject: "Task in /repos/Other".into(),
            body: "Unrelated checkout work".into(),
            thread_id: "thr_o".into(),
            kind: crate::db::AgentMessageKind::Note,
            status: "unread".into(),
            created_at: ten_mins_ago,
        })
        .unwrap();

        // 1) Bare `project="global"` MUST NEVER wildcard-ack `/repos/global` or `/repos/Other`!
        assert_eq!(db.ack_replied_peer_messages("codex", "claude", "global").unwrap(), 0);
        assert_eq!(db.list_agent_messages(Some("codex"), true, 10).unwrap().len(), 2);

        // 2) Watchdog wakes codex for `global_path` -> prompt MUST instruct `project="<global_path>"`
        run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
        let spawns = db.list_spawned_sessions(10).unwrap();
        assert_eq!(spawns.len(), 1);
        assert!(
            spawns[0].prompt.contains(&format!("project=\"{global_path}\"")),
            "M30-03: Reply instruction must use checkout-qualified path, not bare `global`!"
        );
        assert!(
            !spawns[0].prompt.contains("project=\"global\""),
            "M30-03: Reply instruction MUST NEVER emit bare `project=\"global\"`!"
        );

        // 3) Codex replies following the generated instruction (`project=global_path, thread_id=spawns[0].id`)
        let acked = db
            .ack_replied_peer_messages_for_thread("codex", "claude", &global_path, Some(&spawns[0].id))
            .unwrap();
        assert_eq!(acked, 1);
        let remaining_unread: Vec<String> = db
            .list_agent_messages(Some("codex"), true, 10)
            .unwrap()
            .into_iter()
            .filter(|m| m.id == "msg_in_global_checkout" || m.id == "msg_in_other_checkout")
            .map(|m| m.id)
            .collect();
        assert_eq!(
            remaining_unread,
            vec!["msg_in_other_checkout".to_string()],
            "M30-03: Replying to `/repos/global` MUST ack ONLY `/repos/global` and preserve `/repos/Other`!"
        );

        drop(db);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn m30_04_m30_05_m30_06_overflow_promotion_concurrent_patrols_and_active_spawn_query() {
        let base = std::env::temp_dir().join(format!("eq_m30_456_{}", &Uuid::new_v4().simple().to_string()[..8]));
        std::fs::create_dir_all(&base).unwrap();
        let repo_path = base.to_string_lossy().to_string();
        let db = Db::open(&base.join("m30_456.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _rx) = broadcast::channel::<String>(16);
        let expires_soon = (Utc::now() + chrono::Duration::minutes(30)).to_rfc3339();
        let base_ts = Utc::now() - chrono::Duration::minutes(20);

        db.insert_file_lease(&crate::db::AgentFileLease {
            id: "lse_456".into(),
            repo_path: repo_path.clone(),
            file_pattern: "src/app.rs".into(),
            is_literal: true,
            holder_provider: "claude".into(),
            holder_session: "s_claude".into(),
            reason: "work".into(),
            expires_at: expires_soon,
            created_at: base_ts.to_rfc3339(),
        })
        .unwrap();

        // Seed 5 actionable unread messages (4 delivered in batch 1, 5th MUST stay unpromoted!)
        for idx in 1..=5 {
            db.insert_agent_message(&AgentMessage {
                id: format!("msg_batch_{idx}"),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: repo_path.clone(),
                subject: format!("Batch task #{idx}"),
                body: format!("Execute step #{idx}"),
                thread_id: format!("thr_b_{idx}"),
                kind: crate::db::AgentMessageKind::Note,
                status: "unread".into(),
                created_at: (base_ts + chrono::Duration::seconds(idx as i64 * 10)).to_rfc3339(),
            })
            .unwrap();
        }

        // M30-05: Launch 6 overlapping concurrent patrols simultaneously -> EXACTLY ONE spawn!
        let _ = tokio::join!(
            run_watchdog_patrol_once(&db, &cfg, &engine, &tx),
            run_watchdog_patrol_once(&db, &cfg, &engine, &tx),
            run_watchdog_patrol_once(&db, &cfg, &engine, &tx),
            run_watchdog_patrol_once(&db, &cfg, &engine, &tx),
            run_watchdog_patrol_once(&db, &cfg, &engine, &tx),
            run_watchdog_patrol_once(&db, &cfg, &engine, &tx),
        );
        let spawns_1 = db.list_spawned_sessions(10).unwrap();
        assert_eq!(
            spawns_1.len(),
            1,
            "M30-05: 6 overlapping concurrent patrols MUST dispatch EXACTLY ONE session!"
        );
        // M30-04: First 4 messages promoted & delivered; 5th overflow message MUST NOT be promoted!
        assert_eq!(spawns_1[0].delivered_msg_ids.len(), 4);
        {
            let g = state().lock().unwrap();
            for idx in 1..=4 {
                assert!(g.promoted_msg_ids.contains(&format!("msg_batch_{idx}")));
            }
            assert!(
                !g.promoted_msg_ids.contains("msg_batch_5"),
                "M30-04: Undelivered 5th message MUST stay unpromoted for subsequent delivery!"
            );
            assert!(
                !g.in_flight_wake_keys
                    .contains(&("codex".to_string(), crate::config::canonical_repo_key(&repo_path))),
                "M30-05: In-flight reservation must be released after dispatch completes!"
            );
        }

        // M30-06: Insert 35 NEWER completed (`succeeded`) sessions AFTER the older `queued` spawn,
        // clear cooldown, and verify the watchdog STILL sees the older active `queued` session!
        for i in 1..=35 {
            db.insert_spawned_session(&SpawnedSession {
                id: format!("ses_done_{i:02}"),
                target_provider: "gemini".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: format!("/other/repo_{i}"),
                project: format!("repo_{i}"),
                title: format!("Completed {i}"),
                prompt: "done".into(),
                mode: "cli_autonomous".into(),
                status: "succeeded".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                created_at: (Utc::now() + chrono::Duration::seconds(i as i64)).to_rfc3339(),
                started_at: None,
                finished_at: Some(Utc::now().to_rfc3339()),
                delivered_msg_ids: Vec::new(),
            })
            .unwrap();
        }
        let canon_k = crate::config::canonical_repo_key(&repo_path);
        {
            let mut g = state().lock().unwrap();
            g.last_wake_by_key.remove(&("codex".to_string(), canon_k.clone()));
        }
        run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
        assert_eq!(
            db.list_active_spawned_sessions().unwrap().len(),
            1,
            "M30-06: Older queued session hidden behind 35 newer completed rows MUST still block duplicate spawns!"
        );

        // Once the first spawn completes (`succeeded`), the 5th overflow message MUST be delivered!
        let mut first_done = spawns_1[0].clone();
        first_done.status = "succeeded".into();
        db.update_spawned_session(&first_done).unwrap();
        // Verify replying to session 1 acknowledges ONLY messages 1..4, keeping msg_batch_5 unread!
        assert_eq!(
            db.ack_replied_peer_messages_for_thread("codex", "claude", &repo_path, Some(&first_done.id))
                .unwrap(),
            4
        );
        run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
        let active_after_overflow = db.list_active_spawned_sessions().unwrap();
        assert_eq!(
            active_after_overflow.len(),
            1,
            "M30-04: Undelivered 5th message MUST dispatch cleanly once the first session finishes!"
        );
        assert_eq!(
            active_after_overflow[0].delivered_msg_ids,
            vec!["msg_batch_5".to_string()]
        );
        assert!(active_after_overflow[0].prompt.contains("msg_batch_5"));

        // M30-05 deterministic rollback: holding an in-flight guard blocks concurrent patrol,
        // and dropping the guard (simulating dispatch failure/cancel) cleanly re-enables dispatch!
        let mut second_done = active_after_overflow[0].clone();
        second_done.status = "succeeded".into();
        db.update_spawned_session(&second_done).unwrap();
        {
            let mut g = state().lock().unwrap();
            g.last_wake_by_key.remove(&("codex".to_string(), canon_k.clone()));
        }
        db.insert_agent_message(&AgentMessage {
            id: "msg_after_guard".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: repo_path.clone(),
            subject: "Post-rollback task".into(),
            body: "Run after guard release".into(),
            thread_id: "thr_rb".into(),
            kind: crate::db::AgentMessageKind::Note,
            status: "unread".into(),
            created_at: base_ts.to_rfc3339(),
        })
        .unwrap();
        {
            let mut g = state().lock().unwrap();
            g.in_flight_wake_keys.insert(("codex".to_string(), canon_k.clone()));
        }
        let guard = WakeReservationGuard::new(("codex".to_string(), canon_k.clone()));
        run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
        assert!(
            db.list_active_spawned_sessions().unwrap().is_empty(),
            "M30-05: Active in-flight reservation MUST block overlapping patrol!"
        );
        drop(guard); // Simulates rollback on error or task cancellation
        run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
        let active_after_rb = db.list_active_spawned_sessions().unwrap();
        assert_eq!(
            active_after_rb.len(),
            1,
            "M30-05: Dropping reservation guard must recover eligibility cleanly!"
        );
        assert_eq!(
            active_after_rb[0].delivered_msg_ids,
            vec!["msg_after_guard".to_string()]
        );

        drop(db);
        let _ = std::fs::remove_dir_all(&base);
    }
}
