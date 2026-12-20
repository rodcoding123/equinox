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
    /// M31-07: Explicit opt-in for intentional parallel manual sessions on the same
    /// `(target_provider, canonical_checkout)`. Defaults to `false` so manual and watchdog
    /// dispatches share one atomic active-session reservation!
    #[serde(default)]
    pub allow_parallel: bool,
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
    /// H37-03: Exclusive collector ownership token minted by `GET /api/orchestrator/dispatch-queue`.
    #[serde(default)]
    pub claim_token: Option<String>,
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

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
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
    /// M41-05: Active `antigravity_queue` rows upgraded from Cycle 40/41 without verified
    /// pre-Cycle-38 provenance (require explicit collector reauthorization or operator rearm).
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub unverified_legacy_sessions: usize,
    /// L41-01: Non-empty whenever SQLite errors prevented loading one or more status metrics,
    /// distinguishing unavailable telemetry from genuine zero counts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub status_errors: Vec<String>,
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
        crate::db::canonical_peer_provider(p),
        Some("claude" | "codex" | "gemini" | "dashboard")
    )
}

/// M34-04: Exact canonical provider normalizer delegating to `db::canonical_peer_provider`
/// (NEVER substring matching!).
fn norm_provider(p: &str) -> String {
    crate::db::canonical_peer_provider(p)
        .map(String::from)
        .unwrap_or_else(|| p.trim().to_ascii_lowercase())
}

/// M34-03 + M35-01 + M36-03: Restores retry eligibility in watchdog state using the PERSISTED
/// enqueue-time `persisted_checkout_canon_key` (NEVER recomputing from a potentially collapsed
/// checkout path!) so an invalidated nested checkout clears its own cooldown without touching an
/// unrelated parent repo's cooldown!
fn restore_uncollected_delivery_eligibility(
    target_provider: &str,
    persisted_checkout_canon_key: &str,
    revoked_msg_ids: &[String],
) {
    let prov = norm_provider(target_provider);
    // M37-07: Use `.trim()` exclusively for emptiness check — preserve verbatim POSIX key bytes!
    let has_ck = !persisted_checkout_canon_key.trim().is_empty();
    if let Ok(mut g) = state().lock() {
        for mid in revoked_msg_ids {
            g.promoted_msg_ids.remove(mid);
        }
        if !revoked_msg_ids.is_empty() && has_ck {
            g.last_wake_by_key
                .remove(&(prov, persisted_checkout_canon_key.to_string()));
        }
    }
}

/// M35-01 + M36-04: Linearizably commits watchdog promotion by acquiring `state().lock()` FIRST
/// and verifying live SQLite `status` & `delivery_trusted` WHILE holding `state().lock()` (strict
/// lock DAG `state()` -> `db.conn`, zero eviction hazard across any number of revocations!).
fn commit_watchdog_dispatch_promotion(
    db: &Db,
    sess: &SpawnedSession,
    wake_key: &(String, String),
    delivered_ids: &[String],
    action_pt: String,
    reservation_guard: &mut WakeReservationGuard,
) -> bool {
    let mut g = state().lock().unwrap();
    let live_ok = db
        .get_spawned_session(&sess.id)
        .ok()
        .flatten()
        .map(|live| {
            live.status != "failed"
                && (delivered_ids.is_empty() || live.delivery_trusted)
        })
        .unwrap_or(false);
    if !live_ok {
        g.in_flight_wake_keys.remove(wake_key);
        reservation_guard.disarm();
        return false;
    }
    g.last_wake_by_key.insert(wake_key.clone(), Instant::now());
    for mid in delivered_ids {
        g.promoted_msg_ids.insert(mid.clone());
    }
    g.auto_wakes_triggered += 1;
    g.last_action_pt = Some(action_pt);
    g.in_flight_wake_keys.remove(wake_key);
    reservation_guard.disarm();
    true
}

/// M31-04 + H41-01 + M41-02: Returns `true` for Equinox-generated synthetic dispatch / lifecycle
/// notifications (`[Spawn ...]`, `[Spawn]`, `[Auto-Wake]`, `[Falha ...]`, `[Falha]`, `[Concluído ...]`,
/// `[Overwatch]`) — aligned 1-to-1 with `Db::SQL_SWEEP_NON_SYNTHETIC_VALID`!
pub fn is_synthetic_dispatch_subject(subject: &str) -> bool {
    let trimmed = subject.trim();
    let subj_l = trimmed.to_lowercase();
    subj_l.starts_with("[spawn ")
        || subj_l == "[spawn]"
        || subj_l.contains("[auto-wake]")
        || subj_l.starts_with("[falha ")
        || subj_l == "[falha]"
        || subj_l.starts_with("[concluído ")
        || subj_l == "[concluído]"
        || subj_l.starts_with("[concluido ")
        || subj_l == "[concluido]"
        || subj_l.starts_with("[overwatch]")
}

/// M37-05 + H38-04 + M38-08 + M39-01 + M39-02 + M39-03 + H39-03 + H39-04 + H40-02 + M40-01 +
/// H41-01..03 + M41-01..02 + L41-01: Unbounded starvation-free keyset-paginated background sweep:
/// - Fails closed on SQLite errors (never silently swallows errors into false/empty).
/// - Pages ALL actionable unread rows via `(created_at_ns, id)` keyset cursor to exhaustion (no
///   fixed 10,000-row starvation cap!), with SQL synthetic/`unresolved_invalid` filtering aligned
///   1-to-1 with Rust.
/// - Pages per-pair replies globally across ALL canonical aliases in ONE query (`page_limit + 1`),
///   respecting `rearm_after_rowid` chronology and never early-stopping while reserved Relay
///   deliveries or active relay windows still require scanning.
/// - Enforces unconditional collector ownership on ALL `antigravity_queue` acknowledgments!
pub fn sweep_replied_peer_messages(db: &Db) -> usize {
    const SWEEP_PAGE_SIZE: usize = 500;

    let mut unread_msgs: Vec<crate::db::SweepMessageMeta> = Vec::new();
    let mut unread_cursor: Option<(i64, String)> = None;
    loop {
        let cursor_ref = unread_cursor.as_ref().map(|(ns, id)| (*ns, id.as_str()));
        let page = match db.list_unread_for_sweep_page(cursor_ref, SWEEP_PAGE_SIZE) {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(error = %e, "Sweep aborted: failed to load unread messages page");
                return 0;
            }
        };
        let hit_limit = page.len() >= SWEEP_PAGE_SIZE;
        let next_cur = page
            .last()
            .map(|last| (last.created_at_ns.unwrap_or(0), last.id.clone()));
        unread_msgs.extend(page);
        if !hit_limit {
            break;
        }
        // Strict monotonic progress guard against malformed cursor loops
        if next_cur.is_none() || next_cur <= unread_cursor {
            break;
        }
        unread_cursor = next_cur;
    }
    let active_relays = match db.list_active_relay_session_windows() {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, "Sweep aborted: failed to load active relay windows");
            return 0;
        }
    };
    let reserved_delivery_ids = match db.list_reserved_delivery_msg_ids() {
        Ok(ids) => ids,
        Err(e) => {
            tracing::error!(error = %e, "Sweep aborted: failed to load reserved message deliveries");
            return 0;
        }
    };
    if unread_msgs.is_empty() && active_relays.is_empty() {
        return 0;
    }

    let mut min_ns_by_pair: HashMap<(String, String), i64> = HashMap::new();
    // M42-01 + M43-03: Index required recovery floors per `(from, to) -> project_key -> BTreeSet<floor_rowid>`
    // so reply scanning resolves eligible floors in O((R + F) log F) instead of O(R * F)!
    let mut needed_floors_by_pair_pk: HashMap<
        (String, String),
        HashMap<String, std::collections::BTreeSet<i64>>,
    > = HashMap::new();
    let mut msg_rearm_floor_by_id: HashMap<String, i64> = HashMap::new();
    let mut has_relay_or_reserved_for_pair: HashSet<(String, String)> = HashSet::new();
    let mut record_pair_watermark =
        |from_c: &str, to_c: &str, ts_ns: i64, pk_opt: Option<&str>, floor_rowid: i64, is_reserved: bool| {
            let pair_key = (from_c.to_string(), to_c.to_string());
            min_ns_by_pair
                .entry(pair_key.clone())
                .and_modify(|cur| {
                    if ts_ns < *cur {
                        *cur = ts_ns;
                    }
                })
                .or_insert(ts_ns);
            if is_reserved {
                has_relay_or_reserved_for_pair.insert(pair_key.clone());
            } else if let Some(pk) = pk_opt {
                needed_floors_by_pair_pk
                    .entry(pair_key)
                    .or_default()
                    .entry(pk.to_string())
                    .or_default()
                    .insert(floor_rowid);
            }
        };
    let peers = ["claude", "codex", "gemini", "dashboard"];

    for m in &unread_msgs {
        if !is_peer_provider(&m.from_provider)
            || is_synthetic_dispatch_subject(&m.subject)
            || m.checkout_state.as_deref() == Some("unresolved_invalid")
        {
            continue;
        }
        let Some(u_from) = crate::db::canonical_peer_provider(&m.from_provider) else {
            continue;
        };
        let floor_rowid = m.rearm_after_rowid.unwrap_or(0);
        if floor_rowid > 0 {
            msg_rearm_floor_by_id.insert(m.id.clone(), floor_rowid);
        }
        let base_ts_ns = m
            .created_at_ns
            .or_else(|| crate::db::parse_rfc3339_utc_nanos(&m.created_at))
            .unwrap_or(0);
        // M43-04: Never advance the preliminary reply scan floor up to `rearmed_at_ns`!
        // A post-rearm reply (`rowid > rearm_after_rowid`) under a multi-second clock rollback
        // still satisfies `reply_dt >= msg.created_at_ns`, so scanning from `base_ts_ns` guarantees
        // no reply passing final validation can ever be dropped by the preliminary SQL window!
        let ts_ns = base_ts_ns;
        let is_reserved = reserved_delivery_ids.contains(&m.id);
        let msg_is_path = m.project.contains('/') || m.project.contains('\\');
        let target_pk_opt = if !msg_is_path {
            crate::db::canonical_reply_project_key(&m.project)
        } else if let Some(pck) = m.checkout_canon_key.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(format!("path:{pck}"))
        } else if m.checkout_state.is_none() {
            crate::db::canonical_reply_project_key(&m.project)
        } else {
            None
        };
        let to_l = m.to_provider.trim().to_ascii_lowercase();
        if to_l == "all" {
            for &p in &peers {
                if p != u_from {
                    record_pair_watermark(
                        p,
                        u_from,
                        ts_ns,
                        target_pk_opt.as_deref(),
                        floor_rowid,
                        is_reserved,
                    );
                }
            }
        } else if let Some(u_to) = crate::db::canonical_peer_provider(&to_l) {
            if u_to != u_from && peers.contains(&u_to) {
                record_pair_watermark(
                    u_to,
                    u_from,
                    ts_ns,
                    target_pk_opt.as_deref(),
                    floor_rowid,
                    is_reserved,
                );
            }
        }
    }
    for (target_prov, req_by, created_at) in &active_relays {
        let ts_ns = crate::db::parse_rfc3339_utc_nanos(created_at).unwrap_or(0);
        if let Some(tf) = crate::db::canonical_peer_provider(target_prov) {
            if let Some(rt) = crate::db::canonical_peer_provider(req_by) {
                if rt != tf && peers.contains(&rt) {
                    record_pair_watermark(tf, rt, ts_ns, None, 0, true);
                }
            } else {
                for &p in &peers {
                    if p != tf {
                        record_pair_watermark(tf, p, ts_ns, None, 0, true);
                    }
                }
            }
        }
    }
    if min_ns_by_pair.is_empty() {
        return 0;
    }

    // M42-01: O(1) indexed maps keyed WITH each distinct source recovery floor `(from_c, to_c, pk, floor_rowid)`
    // so an ineligible historical reply (`rowid <= floor`) can NEVER shadow a fresh eligible reply!
    let mut latest_reply_by_proj_floor: HashMap<
        (String, String, String, i64),
        (chrono::DateTime<Utc>, String, i64),
    > = HashMap::new();
    #[allow(clippy::type_complexity)]
    type SessionReplyEntry = (
        String,
        String,
        chrono::DateTime<Utc>,
        String,
        i64,
        String,
        String,
        Option<String>,
        Option<bool>,
        Option<String>,
        Option<crate::db::AgentMessageOutcome>,
        bool,
    );
    let mut session_replies_by_msg_id: HashMap<String, Vec<SessionReplyEntry>> = HashMap::new();
    let mut validated_reply_pk_cache: HashMap<
        (String, Option<String>, Option<bool>, Option<String>),
        Option<String>,
    > = HashMap::new();

    for ((from_pair, to_pair), min_ns) in &min_ns_by_pair {
        let mut cursor: Option<(i64, String)> = None;
        let mut unresolved_by_pk = needed_floors_by_pair_pk
            .get(&(from_pair.clone(), to_pair.clone()))
            .cloned()
            .unwrap_or_default();
        let had_pk_targets = !unresolved_by_pk.is_empty();
        let needs_relay_scan =
            has_relay_or_reserved_for_pair.contains(&(from_pair.clone(), to_pair.clone()));

        loop {
            let cursor_ref = cursor.as_ref().map(|(ns, id)| (*ns, id.as_str()));
            let (page, next_cursor) = match db.list_targeted_peer_replies_for_pair_page(
                from_pair,
                to_pair,
                *min_ns,
                cursor_ref,
                SWEEP_PAGE_SIZE,
            ) {
                Ok(res) => res,
                Err(e) => {
                    tracing::error!(
                        from = %from_pair,
                        to = %to_pair,
                        error = %e,
                        "Sweep aborted: failed to query targeted peer replies page"
                    );
                    return 0;
                }
            };
            for m in &page {
                if is_synthetic_dispatch_subject(&m.subject)
                    || m.checkout_state.as_deref() == Some("unresolved_invalid")
                {
                    continue;
                }
                let Some(from_c) = crate::db::canonical_peer_provider(&m.from_provider)
                    .filter(|p| matches!(*p, "claude" | "codex" | "gemini" | "dashboard"))
                else {
                    continue;
                };
                let Some(to_c) = crate::db::canonical_peer_provider(&m.to_provider)
                    .filter(|p| matches!(*p, "claude" | "codex" | "gemini" | "dashboard"))
                else {
                    continue;
                };
                if from_c == to_c {
                    continue;
                }
                let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&m.created_at) else {
                    continue;
                };
                let dt_utc = dt.with_timezone(&Utc);
                let from_p = from_c.to_string();
                let to_p = to_c.to_string();

                let mut exec_verified = m.execution_verified;
                if !active_relays.is_empty() && m.session_outcome.is_some() {
                    match db.complete_relay_session_on_verified_reply_with_checkout(
                        &m.from_provider,
                        &m.to_provider,
                        &m.project,
                        Some(&m.id),
                        m.checkout_canon_key.as_deref(),
                        m.checkout_requires_git,
                        m.checkout_state.as_deref(),
                        None,
                        m.execution_verified,
                        &m.thread_id,
                        m.session_outcome,
                        &format!("Concluído via resposta inbox: {}", m.subject),
                        &m.created_at,
                    ) {
                        Ok(true) => exec_verified = true,
                        Ok(false) => {}
                        Err(e) => {
                            tracing::error!(
                                msg_id = %m.id,
                                error = %e,
                                "Sweep aborted: SQL error completing relay session"
                            );
                            return 0;
                        }
                    }
                }

                let scope = match db.classify_session_ack_scope_with_checkout(
                    &from_p,
                    &m.project,
                    m.checkout_canon_key.as_deref(),
                    m.checkout_requires_git,
                    m.checkout_state.as_deref(),
                    m.session_outcome,
                    exec_verified,
                    None,
                    Some(&m.thread_id),
                ) {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::error!(
                            msg_id = %m.id,
                            error = %e,
                            "Sweep aborted: SQL error classifying session ack scope"
                        );
                        return 0;
                    }
                };
                match scope {
                    crate::db::SessionAckScope::DeliveredIds(ids) => {
                        let tid_clean = m.thread_id.trim().to_string();
                        for mid in ids {
                            // M42-01: Enforce source recovery floor BEFORE collapsing candidates!
                            if let Some(&floor_rowid) = msg_rearm_floor_by_id.get(&mid) {
                                if m.rowid <= floor_rowid {
                                    continue;
                                }
                            }
                            let entries = session_replies_by_msg_id.entry(mid).or_default();
                            if let Some(existing) =
                                entries.iter_mut().find(|e| e.0 == from_p && e.1 == to_p)
                            {
                                if (dt_utc, m.id.as_str()) > (existing.2, existing.3.as_str()) {
                                    *existing = (
                                        from_p.clone(),
                                        to_p.clone(),
                                        dt_utc,
                                        m.id.clone(),
                                        m.rowid,
                                        tid_clean.clone(),
                                        m.project.clone(),
                                        m.checkout_canon_key.clone(),
                                        m.checkout_requires_git,
                                        m.checkout_state.clone(),
                                        m.session_outcome,
                                        exec_verified,
                                    );
                                }
                            } else {
                                entries.push((
                                    from_p.clone(),
                                    to_p.clone(),
                                    dt_utc,
                                    m.id.clone(),
                                    m.rowid,
                                    tid_clean.clone(),
                                    m.project.clone(),
                                    m.checkout_canon_key.clone(),
                                    m.checkout_requires_git,
                                    m.checkout_state.clone(),
                                    m.session_outcome,
                                    exec_verified,
                                ));
                            }
                        }
                    }
                    crate::db::SessionAckScope::SuppressFallback => {}
                    crate::db::SessionAckScope::ProjectFallback => {
                        let cache_key = (
                            m.project.clone(),
                            m.checkout_canon_key.clone(),
                            m.checkout_requires_git,
                            m.checkout_state.clone(),
                        );
                        let pk_opt = if let Some(cached) = validated_reply_pk_cache.get(&cache_key) {
                            cached.clone()
                        } else {
                            match db.resolve_validated_reply_pk(
                                &m.project,
                                m.checkout_canon_key.as_deref(),
                                m.checkout_requires_git,
                                m.checkout_state.as_deref(),
                            ) {
                                Ok(pk) => {
                                    validated_reply_pk_cache.insert(cache_key, pk.clone());
                                    pk
                                }
                                Err(e) => {
                                    tracing::error!(
                                        msg_id = %m.id,
                                        error = %e,
                                        "Sweep aborted: SQL error validating reply checkout"
                                    );
                                    return 0;
                                }
                            }
                        };
                        if let Some(pk) = pk_opt {
                            // M42-01 + M43-03: O(log F) ordered floor resolution! Because replies
                            // arrive in strict descending `(created_at_ns, id)` order, the FIRST
                            // reply with `m.rowid > floor` is guaranteed to be the latest eligible
                            // reply for `(pk, floor)` — each floor is resolved at most once!
                            let mut remove_pk = false;
                            if let Some(floors) = unresolved_by_pk.get_mut(&pk) {
                                let resolved_floors: Vec<i64> =
                                    floors.range(..m.rowid).copied().collect();
                                for floor_rowid in resolved_floors {
                                    floors.remove(&floor_rowid);
                                    latest_reply_by_proj_floor
                                        .entry((from_p.clone(), to_p.clone(), pk.clone(), floor_rowid))
                                        .and_modify(|cur| {
                                            if (dt_utc, m.id.as_str()) > (cur.0, cur.1.as_str()) {
                                                *cur = (dt_utc, m.id.clone(), m.rowid);
                                            }
                                        })
                                        .or_insert_with(|| (dt_utc, m.id.clone(), m.rowid));
                                }
                                remove_pk = floors.is_empty();
                            }
                            if remove_pk {
                                unresolved_by_pk.remove(&pk);
                            }
                        }
                    }
                }
            }
            // M42-01 + M43-03: O(1) early-stop once EVERY `(pk, floor_rowid)` target for this pair
            // has resolved an ELIGIBLE (`rowid > floor_rowid`) validated reply and no relay scan is active!
            let all_pks_resolved = !needs_relay_scan && had_pk_targets && unresolved_by_pk.is_empty();
            if all_pks_resolved || next_cursor.is_none() {
                break;
            }
            // Strict monotonic cursor descent guard
            if cursor.is_some() && next_cursor >= cursor {
                break;
            }
            cursor = next_cursor;
        }
    }

    let mut healed = 0usize;
    for m in &unread_msgs {
        if !is_peer_provider(&m.from_provider)
            || m.checkout_state.as_deref() == Some("unresolved_invalid")
        {
            continue;
        }
        let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&m.created_at) else {
            continue;
        };
        let dt_utc = dt.with_timezone(&Utc);
        let mut session_acked = false;
        if let Some(entries) = session_replies_by_msg_id.get(&m.id) {
            let matching_session_reply = entries
                .iter()
                .filter(|(r_from, r_to, reply_dt, reply_id, reply_rowid, _, _, _, _, _, _, _)| {
                    if let Some(floor_rowid) = m.rearm_after_rowid {
                        if *reply_rowid <= floor_rowid {
                            return false;
                        }
                    }
                    crate::db::peer_reply_matches_message(
                        r_from,
                        r_to,
                        &m.from_provider,
                        &m.to_provider,
                        Some(*reply_dt),
                        Some(dt_utc),
                        true,
                        Some(reply_id.as_str()),
                        Some(m.id.as_str()),
                    )
                })
                .max_by(|a, b| (a.2, a.3.as_str()).cmp(&(b.2, b.3.as_str())));
            if let Some((
                r_from,
                r_to,
                _,
                reply_id,
                _,
                ses_id,
                reply_proj,
                reply_ck,
                reply_rg,
                reply_cs,
                reply_outcome,
                reply_exec_verified,
            )) = matching_session_reply
            {
                match db.ack_message_if_session_still_trusted_atomic(
                    &m.id,
                    ses_id,
                    reply_id,
                    r_from,
                    r_to,
                    reply_proj,
                    reply_ck.as_deref(),
                    *reply_rg,
                    reply_cs.as_deref(),
                    *reply_outcome,
                    *reply_exec_verified,
                ) {
                    Ok(true) => {
                        healed += 1;
                        session_acked = true;
                    }
                    Ok(false) => {}
                    Err(e) => {
                        tracing::error!(
                            msg_id = %m.id,
                            error = %e,
                            "Sweep aborted: SQL error during trusted-session ack"
                        );
                        return healed;
                    }
                }
            }
        }
        if session_acked {
            continue;
        }
        if is_synthetic_dispatch_subject(&m.subject) || reserved_delivery_ids.contains(&m.id) {
            continue;
        }
        let Some(u_from) = crate::db::canonical_peer_provider(&m.from_provider) else {
            continue;
        };
        let msg_is_path = m.project.contains('/') || m.project.contains('\\');
        let target_pk_opt = if !msg_is_path {
            crate::db::canonical_reply_project_key(&m.project)
        } else if let Some(pck) = m.checkout_canon_key.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(format!("path:{pck}"))
        } else if m.checkout_state.is_none() {
            crate::db::canonical_reply_project_key(&m.project)
        } else {
            None
        };
        let Some(target_pk) = target_pk_opt else {
            continue;
        };
        let to_l = m.to_provider.trim().to_ascii_lowercase();
        let mut candidate_repliers: Vec<&str> = Vec::with_capacity(4);
        if to_l == "all" {
            for &p in &peers {
                if p != u_from {
                    candidate_repliers.push(p);
                }
            }
        } else if let Some(u_to) = crate::db::canonical_peer_provider(&to_l) {
            if u_to != u_from && peers.contains(&u_to) {
                candidate_repliers.push(u_to);
            }
        }
        let floor_rowid = m.rearm_after_rowid.unwrap_or(0);
        for replier_c in candidate_repliers {
            let key = (
                replier_c.to_string(),
                u_from.to_string(),
                target_pk.clone(),
                floor_rowid,
            );
            if let Some((reply_dt, reply_id, reply_rowid)) = latest_reply_by_proj_floor.get(&key) {
                if floor_rowid > 0 && *reply_rowid <= floor_rowid {
                    continue;
                }
                if !crate::db::peer_reply_matches_message(
                    replier_c,
                    u_from,
                    &m.from_provider,
                    &m.to_provider,
                    Some(*reply_dt),
                    Some(dt_utc),
                    true,
                    Some(reply_id.as_str()),
                    Some(m.id.as_str()),
                ) {
                    continue;
                }
                match db.ack_unread_message_for_reply_atomic(&m.id, reply_id) {
                    Ok(true) => {
                        healed += 1;
                        break;
                    }
                    Ok(false) => {}
                    Err(e) => {
                        tracing::error!(
                            msg_id = %m.id,
                            reply_id = %reply_id,
                            error = %e,
                            "Sweep aborted: SQL error during project-fallback atomic ack"
                        );
                        return healed;
                    }
                }
            }
        }
    }
    healed
}

/// H40-01 + M46-01 + CL-L39-03: Atomically re-arms an eligible `'uncertain_timeout'`,
/// `'failed_after_handoff'`, or state-bound ownerless ambiguous legacy delivery in SQLite
/// (recording durable rearm provenance so migration never resurrects it) AND immediately clears
/// the live Watchdog in-memory promotion/cooldown state after commit!
pub fn rearm_message_delivery_and_clear_watchdog_with_expected(
    db: &Db,
    tx: &broadcast::Sender<String>,
    msg_id: &str,
    expected_generation: Option<i64>,
) -> anyhow::Result<bool> {
    let Some((target_provider, checkout_canon_key)) =
        db.rearm_message_delivery_with_expected(msg_id, expected_generation)?
    else {
        return Ok(false);
    };
    restore_uncollected_delivery_eligibility(
        &target_provider,
        &checkout_canon_key,
        &[msg_id.to_string()],
    );
    let _ = tx.send(
        json!({"type": "orchestrator_updated", "data": {"rearmed_message_id": msg_id}}).to_string(),
    );
    Ok(true)
}

#[cfg(test)]
pub fn rearm_message_delivery_and_clear_watchdog(
    db: &Db,
    tx: &broadcast::Sender<String>,
    msg_id: &str,
) -> anyhow::Result<bool> {
    rearm_message_delivery_and_clear_watchdog_with_expected(db, tx, msg_id, None)
}

/// Returns `true` for receipt/status/telemetry subjects that should NOT trigger
/// mid-turn urgent whispers, urgent-inbox counters, or Watchdog auto-wake spawns.
pub fn is_non_actionable_subject(subject: &str) -> bool {
    let trimmed = subject.trim();
    let subj_l = trimmed.to_ascii_lowercase();
    is_synthetic_dispatch_subject(trimmed)
        || subj_l == "ack"
        || subj_l.starts_with("ack ")
        || subj_l.starts_with("ack:")
        || subj_l.contains("] ack ")
        || subj_l.contains("| ack ")
        || subj_l.contains("· ack ")
}

const URGENT_INBOX_PER_PROVIDER_CAP: usize = 8;

/// M32-06: Builds the prioritized urgent-inbox slice (newest-first with per-recipient provider
/// caps) so a burst of older messages for one provider can NEVER starve newer instructions for
/// another provider (e.g., 20+ older Gemini messages hiding 1 newer Codex message).
pub fn build_urgent_inbox_entries(db: &Db) -> Vec<UrgentInboxEntry> {
    let now = Utc::now();
    let cutoff = (now - chrono::Duration::seconds(AUTO_WAKE_MAX_AGE_SECS + 60)).to_rfc3339();
    let msgs = match db.list_unread_agent_messages_since(&cutoff) {
        Ok(m) => m,
        Err(_) => return Vec::new(),
    };
    let mut eligible: Vec<(i64, String, UrgentInboxEntry)> = msgs
        .into_iter()
        .filter(|m| m.status == "unread" && is_peer_provider(&m.from_provider))
        .filter(|m| !m.from_provider.eq_ignore_ascii_case(&m.to_provider))
        .filter(|m| !is_non_actionable_subject(&m.subject))
        .filter_map(|m| {
            let to_norm = norm_provider(&m.to_provider);
            if !matches!(to_norm.as_str(), "claude" | "codex" | "gemini" | "all") {
                return None;
            }
            let parsed_dt = chrono::DateTime::parse_from_rfc3339(&m.created_at)
                .map(|dt| dt.with_timezone(&Utc))
                .ok();
            let age = parsed_dt
                .map(|dt| (now - dt).num_seconds())
                .unwrap_or(0);
            let max_age = if to_norm == "all" {
                2700 // 45m max for broad "all" broadcasts
            } else {
                AUTO_WAKE_MAX_AGE_SECS // 4h max for direct peer messages
            };
            if age > max_age {
                return None;
            }
            let ts_nanos = parsed_dt
                .and_then(|dt| dt.timestamp_nanos_opt())
                .unwrap_or(0);
            let created_sort = m.created_at.clone();
            Some((
                ts_nanos,
                created_sort,
                UrgentInboxEntry {
                    id: m.id,
                    from_provider: norm_provider(&m.from_provider),
                    to_provider: to_norm,
                    project: m.project,
                    subject: m.subject,
                    body_preview: m.body.chars().take(260).collect(),
                    created_at: m.created_at,
                },
            ))
        })
        .collect();
    // Newest first so mid-turn hook whispers always surface fresh peer instructions first.
    eligible.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.id.cmp(&a.2.id))
    });
    let mut per_provider: HashMap<String, usize> = HashMap::new();
    let mut entries: Vec<UrgentInboxEntry> = Vec::new();
    for (_, _, entry) in eligible {
        let count = per_provider.entry(entry.to_provider.clone()).or_insert(0);
        if *count >= URGENT_INBOX_PER_PROVIDER_CAP {
            continue;
        }
        *count += 1;
        entries.push(entry);
    }
    entries
}

/// Persists ONLY genuinely unanswered, recent, actionable unread peer-to-peer messages (`codex`/`claude`/`gemini`/`dashboard`)
/// to `~/.equinox/urgent_inbox.json` so PreToolUse hooks can inject them mid-turn in <0.2ms.
/// Stale broadcast messages (`to_provider == "all"` >45m old), direct messages >4h old, and ACK/status receipts are skipped.
pub fn sync_urgent_inbox_disk_cache(db: &Db) -> usize {
    let _ = sweep_replied_peer_messages(db);
    let entries = build_urgent_inbox_entries(db);
    let count = entries.len();
    if !cfg!(test) {
        if let Ok(txt) = serde_json::to_string(&entries) {
            let _ = std::fs::write(urgent_inbox_disk_path(), txt);
        }
    }
    count
}

/// L33-02 + CL-L34-02: Selects up to 3 urgent whisper hits for `provider_id` while guaranteeing
/// newest direct peer instructions are NEVER displaced by a burst of newer `"all"` broadcasts
/// (sorts direct & broadcast pools newest-first independently of caller order, then reserves up
/// to 2 slots for newest direct messages before filling remaining slots from broadcasts/directs).
pub fn select_urgent_whisper_hits<'a>(
    entries: &'a [UrgentInboxEntry],
    provider_id: &str,
) -> Vec<&'a UrgentInboxEntry> {
    let p_norm = norm_provider(provider_id);
    let mut direct: Vec<&UrgentInboxEntry> = entries
        .iter()
        .filter(|e| e.to_provider == p_norm)
        .collect();
    let mut broadcasts: Vec<&UrgentInboxEntry> = entries
        .iter()
        .filter(|e| e.to_provider == "all")
        .collect();
    let sort_newest_first = |list: &mut Vec<&UrgentInboxEntry>| {
        list.sort_by(|a, b| {
            let ta = chrono::DateTime::parse_from_rfc3339(&a.created_at)
                .ok()
                .and_then(|dt| dt.with_timezone(&Utc).timestamp_nanos_opt())
                .unwrap_or(0);
            let tb = chrono::DateTime::parse_from_rfc3339(&b.created_at)
                .ok()
                .and_then(|dt| dt.with_timezone(&Utc).timestamp_nanos_opt())
                .unwrap_or(0);
            tb.cmp(&ta)
                .then_with(|| b.created_at.cmp(&a.created_at))
                .then_with(|| b.id.cmp(&a.id))
        });
    };
    sort_newest_first(&mut direct);
    sort_newest_first(&mut broadcasts);
    let mut hits: Vec<&UrgentInboxEntry> = Vec::with_capacity(3);
    for d in direct.iter().take(2) {
        hits.push(*d);
    }
    for b in broadcasts.iter() {
        if hits.len() >= 3 {
            break;
        }
        hits.push(*b);
    }
    for d in direct.iter().skip(2) {
        if hits.len() >= 3 {
            break;
        }
        hits.push(*d);
    }
    hits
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
    let hits = select_urgent_whisper_hits(&entries, &p_norm);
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
    "Atue como o Equinox Antigravity Relay Daemon (standing background automation). Arme um `schedule(CronExpression=\"*/2 * * * *\", IsDaemon=true, Prompt=\"Verifique GET http://127.0.0.1:7420/api/orchestrator/dispatch-queue?provider=gemini. Cada item retornado já possui posse exclusiva via `claim_token` (TTL 90s na fila). REGRA DE POSSE ATÔMICA: para cada item com status=queued e claim_token válido, PRIMEIRO confirme a posse com POST http://127.0.0.1:7420/api/orchestrator/sessions/{id}/ack {status:'dispatched_to_app', claim_token:'<claim_token>'} ANTES de abrir qualquer conversa externa. Se retornar 409 Conflict, ABORTE IMEDIATAMENTE sem abrir conversa! SOMENTE após HTTP 200 OK abra a conversa no projeto correspondente usando o modelo solicitado (padrão gemini-4-neon-xhigh), envie POST /ack {status:'running', claim_token:'<claim_token>', external_session_id:'<conv_id>'} (mantendo sempre o mesmo `claim_token` até o fim, inclusive em retry idempotente de `succeeded`/`failed`), e instrua responder via equinox_agent_send com project, thread_id e session_claim_token='<claim_token>' exatos (session_outcome='progress'|'blocked' em updates parciais e 'succeeded'|'failed' apenas no encerramento definitivo). Se falhar antes de abrir a conversa externa, reporte {status:'failed', claim_token:'<claim_token>', error:'<motivo>'} SEM external_session_id para liberar retry automático.\") e rode a primeira checagem imediatamente agora.".to_string()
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
    let mut status_errors: Vec<String> = Vec::new();
    let recent_sessions = match db.list_spawned_sessions(20) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "Failed to load recent_sessions for master status");
            status_errors.push(format!("recent_sessions: {e}"));
            Vec::new()
        }
    };
    let pending_dispatch_count = match db.list_active_spawned_sessions() {
        Ok(rows) => rows.iter().filter(|s| s.status == "queued").count(),
        Err(e) => {
            tracing::warn!(error = %e, "Failed to load active spawned sessions for master status");
            status_errors.push(format!("pending_dispatch_count: {e}"));
            0
        }
    };
    let cutoff_4h = (now - chrono::Duration::seconds(AUTO_WAKE_MAX_AGE_SECS + 60)).to_rfc3339();
    let urgent_unread_peer_messages = match db.list_unread_agent_messages_since(&cutoff_4h) {
        Ok(msgs) => msgs
            .into_iter()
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
            .count(),
        Err(e) => {
            tracing::warn!(error = %e, "Failed to load urgent unread peer messages for master status");
            status_errors.push(format!("urgent_unread_peer_messages: {e}"));
            0
        }
    };

    let expiring_soon_leases = match db.list_active_leases(None) {
        Ok(leases) => leases
            .into_iter()
            .filter(|l| {
                chrono::DateTime::parse_from_rfc3339(&l.expires_at)
                    .map(|dt| {
                        let rem = (dt.with_timezone(&Utc) - now).num_seconds();
                        rem > 0 && rem <= 20 * 60
                    })
                    .unwrap_or(false)
            })
            .count(),
        Err(e) => {
            tracing::warn!(error = %e, "Failed to load active file leases for master status");
            status_errors.push(format!("expiring_soon_leases: {e}"));
            0
        }
    };

    let unverified_legacy_sessions = match db.count_unverified_legacy_sessions() {
        Ok(cnt) => cnt,
        Err(e) => {
            tracing::warn!(error = %e, "Failed to count unverified legacy sessions for master status");
            status_errors.push(format!("unverified_legacy_sessions: {e}"));
            0
        }
    };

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
        unverified_legacy_sessions,
        status_errors,
    }
}

/// H40-04 + L41-02: Activates durable `delivery_trusted = 1` + `execution_started = 1` with
/// explicit distinction between `Ok(true)` (confirmed DB update), `Ok(false)` (0 rows updated —
/// session already terminal/revoked, NEVER pretend trusted!), and `Err` (retry once & log!).
fn activate_delivery_trust_with_retry(db: &Db, sess: &mut SpawnedSession) {
    match db.activate_session_delivery_trust(&sess.id) {
        Ok(true) => sess.delivery_trusted = true,
        Ok(false) => {
            sess.delivery_trusted = false;
            tracing::warn!(
                session_id = %sess.id,
                "activate_session_delivery_trust updated 0 rows; keeping in-memory delivery_trusted=false"
            );
        }
        Err(first_err) => {
            tracing::warn!(
                session_id = %sess.id,
                error = %first_err,
                "Retrying activate_session_delivery_trust after transient SQLite error"
            );
            match db.activate_session_delivery_trust(&sess.id) {
                Ok(true) => sess.delivery_trusted = true,
                Ok(false) => {
                    sess.delivery_trusted = false;
                    tracing::warn!(
                        session_id = %sess.id,
                        "Retry of activate_session_delivery_trust updated 0 rows; keeping delivery_trusted=false"
                    );
                }
                Err(e) => {
                    sess.delivery_trusted = false;
                    tracing::error!(
                        session_id = %sess.id,
                        error = %e,
                        "Failed to activate delivery_trusted after launch; execution deduplication remains preserved via started_at/status"
                    );
                }
            }
        }
    }
}

/// H33-02 + H34-01 + H38-01 + M38-04: Revalidates that the target checkout directory AND every
/// explicit origin path (WITH its persisted ingestion-time `(checkout_canon_key, requires_git)`!)
/// STILL pass single-snapshot checkout integrity and resolve to `expected_canon_key`.
fn checkout_identity_intact(
    repo_path: &str,
    expected_canon_key: &str,
    explicit_origins: &[(String, Option<String>, Option<bool>)],
) -> bool {
    if expected_canon_key.is_empty() {
        return false;
    }
    let Ok((live_ck, _)) = crate::config::snapshot_checkout_identity_strict(repo_path) else {
        return false;
    };
    if live_ck != expected_canon_key {
        return false;
    }
    for (orig, persisted_ck, persisted_rg) in explicit_origins {
        if let Some(pck) = persisted_ck.as_deref().filter(|s| !s.trim().is_empty()) {
            if pck != expected_canon_key
                || !crate::config::validate_persisted_session_checkout(orig, Some(pck), *persisted_rg)
            {
                return false;
            }
        } else {
            let Ok((orig_ck, _)) = crate::config::snapshot_checkout_identity_strict(orig) else {
                return false;
            };
            if orig_ck != expected_canon_key {
                return false;
            }
        }
    }
    true
}

/// M33-06: Maps terminal `WorkOrder` outcomes (including successful automatic escalation!) onto
/// canonical `SpawnedSession` terminal states while preserving escalation metadata in summary.
fn map_local_work_order_outcome(
    done: &crate::db::WorkOrder,
) -> (&'static str, Option<String>, Option<String>) {
    match done.status.as_str() {
        "succeeded" | "applied" => (
            "succeeded",
            done.summary.clone().or_else(|| done.error.clone()),
            None,
        ),
        "escalated" => {
            let esc_target = done.escalate_to.as_deref().unwrap_or("frontier");
            let detail = done
                .summary
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Concluído via escalonamento automático.");
            (
                "succeeded",
                Some(format!("Escalonado com sucesso ({esc_target}): {detail}")),
                None,
            )
        }
        other => (
            "failed",
            done.summary.clone().or_else(|| done.error.clone()),
            done.error
                .clone()
                .or_else(|| Some(format!("Work Order terminou com status `{other}`."))),
        ),
    }
}

/// Universal Master Orchestrator spawner: launches a cross-provider session on Claude, Codex,
/// Antigravity/Gemini (via `agy`/`gemini` CLI OR the native Antigravity Dispatch Queue), or Local GPU.
/// External HTTP/MCP callers NEVER supply `delivered_msg_ids` (M31-03).
pub async fn spawn_provider_session(
    db: Db,
    cfg: EquinoxConfig,
    engine: LocalEngineManager,
    tx: broadcast::Sender<String>,
    req: SpawnSessionReq,
) -> Result<SpawnedSession> {
    spawn_provider_session_internal(db, cfg, engine, tx, req, Vec::new(), false, false, None, &[]).await
}

/// Trusted internal spawner used by both `spawn_provider_session` and `run_watchdog_patrol_once`.
/// Enforces:
/// - `H31-01` + `H32-01` + `H33-02` + `M33-05`: Absolute existing checkout directory validated and
///   re-verified against `expected_canon_key` & explicit origin paths right before process launch.
/// - `M31-03` + `M32-02` + `M33-01`: Delivery metadata (`delivered_msg_ids`) is supplied exclusively
///   by trusted internal watchdog deliveries and `delivery_trusted` is activated ONLY AFTER launch!
/// - `M31-07`: Coordinates manual and watchdog dispatches via shared reservation + atomic SQLite
///   `BEGIN IMMEDIATE` conflict check unless caller explicitly passes `allow_parallel = true`.
/// - `M32-01`: CLI autonomous branch spawns the child process synchronously BEFORE returning `Ok`.
#[allow(clippy::too_many_arguments)]
async fn spawn_provider_session_internal(
    db: Db,
    cfg: EquinoxConfig,
    engine: LocalEngineManager,
    tx: broadcast::Sender<String>,
    req: SpawnSessionReq,
    delivered_msg_ids: Vec<String>,
    trusted_delivery: bool,
    reservation_already_held: bool,
    expected_canon_key: Option<&str>,
    explicit_origins: &[(String, Option<String>, Option<bool>)],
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

    // H31-01 + M31-01 + M33-05 + H34-01 + M38-04: Preserve authoritative checkout path bytes
    // verbatim and validate ONE consistent single-snapshot checkout identity BEFORE spawning!
    let repo_clean = req.repo_path.clone();
    let (canon_key, _) = crate::config::snapshot_checkout_identity_strict(&repo_clean).map_err(|e| {
        anyhow!(
            "Diretório de checkout ausente, relativo ou inválido (`{repo_clean}`: {e}) — despacho autônomo recusado."
        )
    })?;
    if let Some(exp_ck) = expected_canon_key {
        if !checkout_identity_intact(&repo_clean, exp_ck, explicit_origins) {
            return Err(anyhow!(
                "Identidade do checkout `{repo_clean}` mudou ou desapareceu durante o despacho — execução abortada."
            ));
        }
    }

    // M31-07: Coordinate manual and watchdog dispatches through the shared in-process reservation
    // guard (unless caller explicitly requested `allow_parallel = true` or watchdog already holds it).
    let _manual_guard = if !req.allow_parallel && !reservation_already_held {
        let key = (target.clone(), canon_key.clone());
        let mut g = state().lock().unwrap();
        if g.in_flight_wake_keys.contains(&key) {
            return Err(anyhow!(
                "Já existe um despacho em andamento para `{target}` em `{repo_clean}`. Use `allow_parallel=true` para forçar sessão paralela."
            ));
        }
        g.in_flight_wake_keys.insert(key.clone());
        Some(WakeReservationGuard::new(key))
    } else {
        None
    };

    let persist_session = |sess: &SpawnedSession| -> Result<()> {
        let inserted = db.insert_spawned_session_validated(sess, &canon_key, req.allow_parallel)?;
        if !inserted {
            return Err(anyhow!(
                "Já existe uma sessão ativa ou entrega duplicada para `{target}` em `{repo_clean}`."
            ));
        }
        Ok(())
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
    let reply_project = repo_clean.clone();
    // M35-03: Require a canonical requester identity (`claude | codex | gemini | dashboard`) so
    // generated reply instructions ALWAYS produce a verifiable, completable `to_provider`!
    let requester = match crate::db::canonical_peer_provider(&req.requested_by) {
        Some(p @ ("claude" | "codex" | "gemini" | "dashboard")) => p.to_string(),
        _ => {
            return Err(anyhow!(
                "Solicitante inválido `{}`. Use `claude`, `codex`, `gemini` ou `dashboard`.",
                req.requested_by
            ));
        }
    };
    let now = Utc::now().to_rfc3339();
    let sid = format!("ses_{}", &Uuid::new_v4().simple().to_string()[..10]);
    // M32-04: Always direct replies back to `requester` (including `"dashboard"`) so immediate
    // acknowledgement AND periodic sweep match `from_provider="dashboard"` cleanly!
    let reply_to = requester.as_str();
    let delivery_trusted = trusted_delivery && !delivered_msg_ids.is_empty();

    let full_prompt = if req.keep_listening {
        format!(
            "{}\n\n[Equinox Master Relay]\n- Projeto: `{}` (`{}`)\n- Solicitado por: `{}` (sessão `{}`)\n- Antes de editar arquivos, reserve-os com `equinox_lease_files` e reporte via `equinox_agent_send(from_provider=\"{}\", to_provider=\"{}\", project=\"{}\", thread_id=\"{}\", session_outcome=\"progress\"|\"blocked\"|\"succeeded\"|\"failed\", ...)` (use `progress`/`blocked` em updates intermediários e `succeeded`/`failed` somente no resultado final).\n- Se estiver no Antigravity e precisar manter o turno ativo durante a madrugada, arme `schedule(CronExpression=\"*/4 * * * *\", ...)` para continuar lendo `equinox_agent_inbox(provider=\"gemini\", unread_only=true)`.",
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
            "{}\n\n[Equinox Master Relay] Projeto: `{}` (`{}`). Reporte progresso (`session_outcome=\"progress\"`), bloqueio (`session_outcome=\"blocked\"`) ou encerramento definitivo (`session_outcome=\"succeeded\"`|\"failed\"`) via `equinox_agent_send(from_provider=\"{}\", to_provider=\"{}\", project=\"{}\", thread_id=\"{}\", session_outcome=...)`.",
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
        let mut sess = SpawnedSession {
            id: sid.clone(),
            target_provider: "local".into(),
            requested_by: requester.clone(),
            // M-07: Attribute local coding sessions to the effective coder model (`coder_model_name`)!
            model: Some(cfg.local_engine.coder_model_name().to_string()),
            repo_path: repo_clean.clone(),
            project: project.clone(),
            title: req.title.trim().to_string(),
            prompt: full_prompt,
            mode: "local_worker".into(),
            status: "running".into(),
            external_session_id: None,
            output_summary: Some("Work Order enfileirado na GPU local.".into()),
            error: None,
            created_at: now.clone(),
            started_at: Some(now),
            finished_at: None,
            delivered_msg_ids,
            // M33-01: Activate delivery trust ONLY AFTER work-order creation succeeds!
            delivery_trusted: false,
        };
        // Persist atomically BEFORE creating the Work Order so conflicting calls never leak an orphan WO!
        persist_session(&sess)?;
        let wo = match worker::create_work_order(
            &db,
            &cfg,
            DispatchWorkOrderReq {
                title: req.title.clone(),
                spec: req.prompt.clone(),
                repo_path: repo_clean,
                files_hint: Vec::new(),
                verify_cmd: None,
                use_worktree: None,
                requested_by: requester,
                max_steps: None,
                escalate_to: None,
                target_engine: Some("local".into()),
            },
        ) {
            Ok(w) => w,
            Err(e) => {
                let _ = db.fail_prelaunch_session_atomic(
                    &sess.id,
                    None,
                    Some(e.to_string()),
                    &Utc::now().to_rfc3339(),
                );
                return Err(e);
            }
        };
        if delivery_trusted {
            activate_delivery_trust_with_retry(&db, &mut sess);
        }
        let wo_id = wo.id.clone();
        sess.external_session_id = Some(wo_id.clone());
        sess.output_summary = Some(format!("Work Order `{wo_id}` enfileirado na GPU local."));
        let _ = db.transition_spawned_session_atomic(
            &sess.id,
            "running",
            sess.external_session_id.clone(),
            sess.output_summary.clone(),
            None,
            &Utc::now().to_rfc3339(),
            crate::db::SessionTransitionActor::InternalDaemon,
        );
        let db_c = db.clone();
        let cfg_c = cfg.clone();
        let eng_c = engine.clone();
        let tx_c = tx.clone();
        let sess_id_bg = sess.id.clone();
        tokio::spawn(async move {
            let res = worker::execute_work_order(db_c.clone(), cfg_c, eng_c, tx_c.clone(), wo_id).await;
            let now_done = Utc::now().to_rfc3339();
            match res {
                Ok(done) => {
                    let (final_status, out_summary, err_opt) = map_local_work_order_outcome(&done);
                    let _ = db_c.transition_spawned_session_atomic(
                        &sess_id_bg,
                        final_status,
                        None,
                        out_summary,
                        err_opt,
                        &now_done,
                        crate::db::SessionTransitionActor::InternalDaemon,
                    );
                }
                Err(e) => {
                    let _ = db_c.transition_spawned_session_atomic(
                        &sess_id_bg,
                        "failed",
                        None,
                        None,
                        Some(e.to_string()),
                        &now_done,
                        crate::db::SessionTransitionActor::InternalDaemon,
                    );
                }
            }
            let _ = tx_c.send(json!({"type": "master_relay_updated", "session_id": sess_id_bg}).to_string());
        });
        let _ = tx.send(json!({"type": "master_relay_updated", "session_id": sid}).to_string());
        return Ok(sess);
    }

    // 2. Check if target CLI is available on PATH
    let cli_available = match target.as_str() {
        "claude" => which_binary(&cfg.providers.claude_bin).is_some(),
        "codex" => which_binary(&cfg.providers.codex_bin).is_some(),
        "gemini" => {
            let configured = cfg.providers.gemini_bin.trim();
            if configured.is_empty() || configured.eq_ignore_ascii_case("gemini") {
                which_binary("agy").is_some() || which_binary("gemini").is_some()
            } else {
                which_binary(configured).is_some()
            }
        }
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
            delivered_msg_ids,
            delivery_trusted,
        };
        // L36-01 + M27-03 + M30-03 + M31-04: Atomically persist BOTH the queued session AND its
        // exact `[Spawn {sid}]` inbox notification inside ONE `BEGIN IMMEDIATE` SQLite transaction
        // so a fast Relay revocation can NEVER race ahead of notification insertion!
        let spawn_msg = AgentMessage {
            id: format!("msg_{}", &Uuid::new_v4().simple().to_string()[..10]),
            from_provider: requester.clone(),
            to_provider: target.clone(),
            project: reply_project.clone(),
            subject: format!("[Spawn {sid}] {}", req.title.trim()),
            body: full_prompt,
            thread_id: sid.clone(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: Utc::now().to_rfc3339(),
        };
        let inserted = db.insert_queued_session_with_notification_atomic(
            &sess,
            &canon_key,
            req.allow_parallel,
            &spawn_msg,
        )?;
        if !inserted {
            return Err(anyhow!(
                "Já existe uma sessão ativa para `{target}` em `{repo_clean}`. Use `allow_parallel=true` para iniciar uma sessão paralela explícita."
            ));
        }
        let _ = db.log_event(
            "agent_mail",
            &requester,
            &format!("Mensagem {} → {}: {}", requester, target, spawn_msg.subject),
            &format!("Projeto {}", reply_project),
            0,
            0,
        );
        let _ = tx.send(json!({"type": "orchestrator_updated"}).to_string());
        sync_urgent_inbox_disk_cache(&db);
        notify::send_desktop_notification(
            &format!("Equinox Master → {} ({})", target.to_uppercase(), project),
            &format!("Nova missão despachada por {requester}: {}", req.title.trim()),
        );
        let _ = tx.send(json!({"type": "master_relay_updated", "session_id": sid}).to_string());
        return Ok(sess);
    }

    // 4. Native CLI Autonomous Execution (Claude / Codex / AGY / Gemini CLI)
    let mut sess = SpawnedSession {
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
        delivered_msg_ids,
        // M33-01: Activate delivery trust ONLY AFTER child OS process launches cleanly!
        delivery_trusted: false,
    };
    persist_session(&sess)?;
    // H33-02: Re-verify checkout identity immediately before OS process spawn so concurrent
    // worktree removal or `.git` stripping can never launch into an unintended parent repo!
    let check_ck = expected_canon_key.unwrap_or(&canon_key);
    if !checkout_identity_intact(&repo_clean, check_ck, explicit_origins) {
        let err_msg = format!(
            "Identidade do checkout `{repo_clean}` mudou antes do lançamento do CLI `{target}`."
        );
        let _ = db.fail_prelaunch_session_atomic(
            &sess.id,
            Some(format!("Falha ao iniciar CLI `{target}`: {err_msg}")),
            Some(err_msg.clone()),
            &Utc::now().to_rfc3339(),
        );
        let _ = tx.send(json!({"type": "master_relay_updated", "session_id": sid}).to_string());
        return Err(anyhow!(err_msg));
    }
    // M32-01 + M33-01: Validate checkout directory, resolve binary, and spawn the OS child process
    // SYNCHRONOUSLY BEFORE activating delivery trust or returning `Ok(sess)` so pre-launch failures
    // atomically revoke delivery authority (`delivery_trusted=0`, `delivered_msg_ids=[]`) and return
    // `Err`, preserving full watchdog retry eligibility without cooldown!
    let launched = match providers::launch_autonomous_provider_process(
        &cfg,
        &target,
        req.model.as_deref(),
        &repo_clean,
        &full_prompt,
    ) {
        Ok(proc) => proc,
        Err(e) => {
            let err_s = e.to_string();
            let _ = db.fail_prelaunch_session_atomic(
                &sess.id,
                Some(format!("Falha ao iniciar CLI `{target}`: {err_s}")),
                Some(err_s),
                &Utc::now().to_rfc3339(),
            );
            let _ = tx.send(json!({"type": "master_relay_updated", "session_id": sid}).to_string());
            return Err(e);
        }
    };
    if delivery_trusted {
        activate_delivery_trust_with_retry(&db, &mut sess);
    }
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
    let tx_c = tx.clone();
    let sess_bg = sess.clone();
    tokio::spawn(async move {
        let res = providers::finish_autonomous_provider_process(launched).await;
        let now_done = Utc::now().to_rfc3339();
        match res {
            Ok((out_text, ext_id)) => {
                let summary: String = out_text.trim().chars().take(1800).collect();
                let out_summary = if summary.is_empty() {
                    "Concluído sem saída textual.".into()
                } else {
                    summary.clone()
                };
                let _ = db_c.transition_spawned_session_atomic(
                    &sess_bg.id,
                    "succeeded",
                    ext_id,
                    Some(out_summary),
                    None,
                    &now_done,
                    crate::db::SessionTransitionActor::InternalDaemon,
                );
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
                            session_outcome: None,
                            session_claim_token: None,
                        },
                    );
                }
            }
            Err(e) => {
                let err_s = e.to_string();
                let _ = db_c.transition_spawned_session_atomic(
                    &sess_bg.id,
                    "failed",
                    None,
                    Some(format!("Falhou: {err_s}")),
                    Some(err_s.clone()),
                    &now_done,
                    crate::db::SessionTransitionActor::InternalDaemon,
                );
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
                            session_outcome: None,
                            session_claim_token: None,
                        },
                    );
                }
            }
        }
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
) -> std::result::Result<SpawnedSession, crate::db::SessionTransitionError> {
    // M32-05 + M33-02 + M34-03 + CL-L33-02: Enforce external-relay ownership (`antigravity_queue`
    // ONLY), legal monotonic forward transitions, and revoke undelivered retry authority if an
    // uncollected `queued` session fails directly before dispatch!
    let now = Utc::now().to_rfc3339();
    let (sess, revoked_ids, persisted_ck) = db.transition_spawned_session_with_revoked(
        id,
        &req.status,
        req.external_session_id,
        req.output_summary,
        req.error,
        &now,
        crate::db::SessionTransitionActor::ExternalRelay,
        req.claim_token.as_deref(),
    )?;
    if !revoked_ids.is_empty() || sess.status == "failed" {
        restore_uncollected_delivery_eligibility(
            &sess.target_provider,
            &persisted_ck,
            &revoked_ids,
        );
    }
    record_antigravity_relay_heartbeat();
    let _ = tx.send(json!({"type": "master_relay_updated", "session_id": sess.id}).to_string());
    Ok(sess)
}

/// M35-07 + L35-02 + M36-01 + M36-02 + M36-03 + H37-03 + CL-L36-02 + H38-02:
/// Transactionally claims & revalidates live `status == 'queued'`, exclusive collector ownership
/// (`ClaimedDispatch { session, claim_token }`), checkout integrity, persisted `checkout_canon_key`,
/// and `checkout_requires_git` inside `BEGIN IMMEDIATE` BEFORE returning executable prompts!
pub fn try_list_validated_queued_dispatches(
    db: &Db,
    tx: &broadcast::Sender<String>,
    provider: Option<&str>,
    limit: usize,
) -> anyhow::Result<Vec<crate::db::ClaimedDispatch>> {
    let candidates = db.list_queued_dispatches_with_expected_keys(provider, limit)?;
    let mut valid = Vec::with_capacity(candidates.len());
    for (cand, _) in candidates {
        let now = Utc::now().to_rfc3339();
        match db.collect_or_invalidate_queued_dispatch_atomic(&cand.id, &now) {
            Ok(crate::db::QueuedDispatchCheckResult::Valid(claimed_dispatch)) => {
                valid.push(claimed_dispatch);
            }
            Ok(crate::db::QueuedDispatchCheckResult::Invalidated {
                session,
                checkout_canon_key,
                revoked_msg_ids,
            }) => {
                restore_uncollected_delivery_eligibility(
                    &session.target_provider,
                    &checkout_canon_key,
                    &revoked_msg_ids,
                );
                let _ = tx.send(
                    json!({"type": "master_relay_updated", "session_id": session.id}).to_string(),
                );
            }
            Ok(crate::db::QueuedDispatchCheckResult::NoLongerQueued) => {
                tracing::debug!(
                    session_id = %cand.id,
                    "Skipped queued dispatch that concurrently transitioned before collection"
                );
            }
            Ok(crate::db::QueuedDispatchCheckResult::AlreadyClaimed) => {
                tracing::debug!(
                    session_id = %cand.id,
                    "Skipped queued dispatch already claimed by another active Relay collector"
                );
            }
            Err(e) => {
                tracing::error!(
                    session_id = %cand.id,
                    error = %e,
                    "Failed collection-time queued dispatch validation"
                );
                return Err(e);
            }
        }
    }
    Ok(valid)
}

#[cfg(test)]
pub fn list_validated_queued_dispatches(
    db: &Db,
    tx: &broadcast::Sender<String>,
    provider: Option<&str>,
    limit: usize,
) -> Vec<crate::db::ClaimedDispatch> {
    match try_list_validated_queued_dispatches(db, tx, provider, limit) {
        Ok(items) => items,
        Err(e) => {
            tracing::error!(error = %e, "list_validated_queued_dispatches failed closed");
            Vec::new()
        }
    }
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

/// M30-02 + H35-01: Explicit alias resolution table separating exact canonical checkout paths
/// from human display/basename aliases, retaining invalidated registrations as `Blocked` so
/// neither aliases nor colliding siblings can silently reroute to a live checkout!
#[derive(Debug, Clone, PartialEq, Eq)]
enum WatchdogAliasTarget {
    Unique { canon_key: String, repo_path: String },
    Blocked,
    Ambiguous,
}

fn path_is_same_or_descendant(candidate_norm: &str, ancestor_norm: &str) -> bool {
    if candidate_norm.is_empty() || ancestor_norm.is_empty() {
        return false;
    }
    if candidate_norm == ancestor_norm {
        return true;
    }
    candidate_norm
        .strip_prefix(ancestor_norm)
        .map(|rest| rest.starts_with('/'))
        .unwrap_or(false)
}

#[derive(Debug, Default)]
struct WatchdogRepoIndex {
    exact_by_canon: HashMap<String, String>,
    alias_by_name: HashMap<String, WatchdogAliasTarget>,
    /// H34-01 + H35-01 + H36-01 + M36-07: Independent checkout root directory identities ONLY
    /// (never ordinary registered working subdirectories like `/P/src` or `live/src`!).
    independent_checkout_boundaries: HashSet<String>,
    /// H35-01 + H36-01: Historically independent checkout roots whose directory disappeared OR
    /// whose `.git` marker vanished (invalidated container worktree OR collapsed onto an ancestor).
    invalidated_checkouts: HashSet<String>,
}

impl WatchdogRepoIndex {
    fn insert_alias(&mut self, raw_alias: &str, canon_key: &str, repo_path: &str) {
        let key = raw_alias.trim().to_ascii_lowercase();
        // M31-02: Reserve the default `"global"` message sentinel from autonomous basename
        // resolution so omitted-project messages NEVER route to a checkout named `global`!
        if key.is_empty() || key == "global" || key.contains('/') || key.contains('\\') {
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
            Some(WatchdogAliasTarget::Blocked) => {
                self.alias_by_name.insert(key, WatchdogAliasTarget::Ambiguous);
            }
            Some(WatchdogAliasTarget::Ambiguous) => {}
        }
    }

    fn insert_blocked_alias(&mut self, raw_alias: &str) {
        let key = raw_alias.trim().to_ascii_lowercase();
        if key.is_empty() || key == "global" || key.contains('/') || key.contains('\\') {
            return;
        }
        match self.alias_by_name.get(&key) {
            None => {
                self.alias_by_name.insert(key, WatchdogAliasTarget::Blocked);
            }
            Some(WatchdogAliasTarget::Unique { .. }) => {
                self.alias_by_name.insert(key, WatchdogAliasTarget::Ambiguous);
            }
            Some(WatchdogAliasTarget::Blocked | WatchdogAliasTarget::Ambiguous) => {}
        }
    }

    /// H36-01 + H37-01 + M36-07: Indexes a durable `known_checkouts` record, preserving ALL
    /// historical display/basename aliases (`rec.aliases`) AND detecting both direct root collapse
    /// (`had_own_git_root == true`) AND descendant historical root drift (`checkout_canon_key`
    /// mismatch on `/P/C/src` when `/P/C` loses `.git`)!
    fn index_known_checkout(&mut self, rec: &crate::db::KnownCheckoutRecord) {
        if rec.raw_norm.trim().is_empty() {
            return;
        }
        self.index_repo_internal(
            rec.display_name.as_deref(),
            &rec.repo_path,
            Some(rec.had_own_git_root),
            Some(rec.checkout_canon_key.as_str()),
            &rec.aliases,
        );
    }

    fn index_repo(&mut self, display_name: Option<&str>, repo_path: &str) {
        self.index_repo_internal(display_name, repo_path, None, None, &[]);
    }

    fn index_repo_internal(
        &mut self,
        display_name: Option<&str>,
        repo_path: &str,
        had_own_git_root: Option<bool>,
        expected_canon_key: Option<&str>,
        historical_aliases: &[String],
    ) {
        let p = Path::new(repo_path);
        if repo_path.trim().is_empty() || !p.is_absolute() {
            return;
        }
        let raw_norm = crate::config::normalize_raw_dir_identity(repo_path);
        if raw_norm.is_empty() {
            return;
        }
        let git_root_opt = crate::config::resolve_git_toplevel_path(p);
        let live_root_norm = git_root_opt
            .as_ref()
            .map(|root| crate::config::normalize_raw_dir_identity(&root.to_string_lossy()));
        let live_is_own_git_root = live_root_norm.as_deref() == Some(raw_norm.as_str());
        let collapsed_to_ancestor = live_root_norm
            .as_deref()
            .map(|r| !r.is_empty() && r != raw_norm)
            .unwrap_or(false);
        // CL-L37-06: Clean single-predicate root check (dead branch removed!).
        let was_independent_git_root = had_own_git_root == Some(true);
        // H37-01-A + M38-05: Detect historical root drift for descendant-only registrations ONLY
        // when the descendant directory STILL exists (so a deleted ordinary subdir `/P/src` NEVER
        // invalidates its healthy parent `/P`!), and validate `exp_ck` independently before
        // marking `exp_ck` invalidated!
        let descendant_root_drifted = match expected_canon_key.filter(|s| !s.trim().is_empty()) {
            Some(exp_ck) if had_own_git_root == Some(false) && exp_ck != raw_norm && p.is_dir() => {
                crate::config::canonical_repo_key(repo_path) != exp_ck
            }
            _ => false,
        };
        let is_ordinary_missing_subdir = !p.is_dir()
            && had_own_git_root == Some(false)
            && expected_canon_key
                .filter(|s| !s.trim().is_empty())
                .map(|exp_ck| exp_ck != raw_norm)
                .unwrap_or(false);
        if is_ordinary_missing_subdir {
            // M38-05: A missing ordinary subdirectory inside a healthy parent repo must NOT
            // invalidate the parent root or poison parent/unrelated aliases!
            return;
        }

        let is_invalidated = !p.is_dir()
            || !crate::config::validate_checkout_git_integrity(p)
            || (was_independent_git_root && !live_is_own_git_root)
            || descendant_root_drifted;
        if is_invalidated || self.invalidated_checkouts.contains(&raw_norm) {
            self.invalidated_checkouts.insert(raw_norm.clone());
            self.independent_checkout_boundaries.insert(raw_norm);
            if descendant_root_drifted {
                if let Some(exp_ck) = expected_canon_key.filter(|s| !s.trim().is_empty()) {
                    let exp_root_healthy = {
                        let ep = Path::new(exp_ck);
                        ep.is_dir()
                            && crate::config::resolve_git_toplevel_path(ep)
                                .map(|r| {
                                    crate::config::normalize_raw_dir_identity(&r.to_string_lossy())
                                })
                                .as_deref()
                                == Some(exp_ck)
                    };
                    if !exp_root_healthy {
                        self.invalidated_checkouts.insert(exp_ck.to_string());
                        self.independent_checkout_boundaries.insert(exp_ck.to_string());
                    }
                }
            }
            if let Some(dn) = display_name.map(str::trim).filter(|s| !s.is_empty()) {
                self.insert_blocked_alias(dn);
            }
            for al in historical_aliases {
                self.insert_blocked_alias(al);
            }
            if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
                self.insert_blocked_alias(fname);
            }
            return;
        }

        // M36-07: An ordinary registered working subdirectory inside an intact Git repo
        // (e.g. `/P/src` or `.equinox-worktrees/live/src` recorded by a Work Order) is NOT an
        // invalidated checkout AND NOT an independent checkout boundary! Index its authoritative
        // Git root instead so `resolve("/P/src")` and `resolve("live/src")` resolve cleanly!
        if collapsed_to_ancestor {
            if let Some(root) = git_root_opt {
                let root_s = root.to_string_lossy().into_owned();
                let root_canon = crate::config::canonical_repo_key(&root_s);
                let root_norm = crate::config::normalize_raw_dir_identity(&root_s);
                if !root_canon.is_empty() && !self.invalidated_checkouts.contains(&root_norm) {
                    self.independent_checkout_boundaries.insert(root_norm);
                    self.exact_by_canon.entry(root_canon).or_insert(root_s);
                }
            }
            return;
        }

        // Healthy independent checkout root (Git root OR standalone non-Git dir):
        self.independent_checkout_boundaries.insert(raw_norm.clone());
        let canon = crate::config::canonical_repo_key(repo_path);
        if canon.is_empty() {
            return;
        }
        match self.exact_by_canon.get(&canon) {
            None => {
                self.exact_by_canon.insert(canon.clone(), repo_path.to_string());
            }
            Some(existing) => {
                let existing_norm = crate::config::normalize_raw_dir_identity(existing);
                if existing_norm != canon && raw_norm == canon {
                    self.exact_by_canon.insert(canon.clone(), repo_path.to_string());
                }
            }
        }
        if let Some(dn) = display_name.map(str::trim).filter(|s| !s.is_empty()) {
            self.insert_alias(dn, &canon, repo_path);
        }
        for al in historical_aliases {
            self.insert_alias(al, &canon, repo_path);
        }
        if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
            self.insert_alias(fname, &canon, repo_path);
        }
    }

    /// Resolves an exact checkout path OR unambiguous display/basename alias into
    /// `(canonical_checkout_key, authoritative_repo_path)`. Enforces:
    /// - `H35-01` + `H36-01`: Rejects invalidated checkouts, ALL descendants of invalidated
    ///   checkouts (e.g. `/P/custom/src`), blocked/ambiguous aliases, and unexpected ancestor
    ///   crossing past any deeper independently registered checkout boundary!
    /// - `M35-06` + `M36-07`: Permits legitimate descendants of healthy repos and worktrees
    ///   (e.g. `/P/src` -> `/P` and `.equinox-worktrees/live/src` -> `.equinox-worktrees/live`),
    ///   even when the subdirectory itself was previously registered as a Work Order `repo_path`!
    fn resolve(&self, raw: &str) -> Option<(String, String)> {
        if raw.trim().is_empty() {
            return None;
        }
        if raw.contains('/') || raw.contains('\\') {
            let p = Path::new(raw);
            let raw_norm = crate::config::normalize_raw_dir_identity(raw);
            // H35-01 + H36-01: Reject any path equal to OR descending from an invalidated checkout!
            if !raw_norm.is_empty()
                && self
                    .invalidated_checkouts
                    .iter()
                    .any(|inv| path_is_same_or_descendant(&raw_norm, inv))
            {
                return None;
            }
            if !crate::config::validate_checkout_git_integrity(p) {
                return None;
            }
            let ck = crate::config::canonical_repo_key(raw);
            if ck.is_empty() {
                return None;
            }
            let rp = self.exact_by_canon.get(&ck)?;
            let rp_norm = crate::config::normalize_raw_dir_identity(rp);
            // H35-01 + M35-06 + M36-07: Only reject ancestor substitution if a MORE SPECIFIC
            // independent checkout boundary sits between `rp` and `raw`!
            if raw_norm != rp_norm {
                let crosses_registered_boundary =
                    self.independent_checkout_boundaries.iter().any(|reg| {
                        reg != &rp_norm
                            && reg.len() > rp_norm.len()
                            && path_is_same_or_descendant(&raw_norm, reg)
                    });
                if crosses_registered_boundary {
                    return None;
                }
            }
            Some((ck, rp.clone()))
        } else {
            let key = raw.trim().to_ascii_lowercase();
            if key == "global" {
                return None;
            }
            match self.alias_by_name.get(&key) {
                Some(WatchdogAliasTarget::Unique { canon_key, repo_path }) => {
                    // M38-05: Repeat invalidated-checkout guard on the alias-resolution branch!
                    let rp_norm = crate::config::normalize_raw_dir_identity(repo_path);
                    if self.invalidated_checkouts.contains(canon_key)
                        || (!rp_norm.is_empty()
                            && self
                                .invalidated_checkouts
                                .iter()
                                .any(|inv| path_is_same_or_descendant(&rp_norm, inv)))
                    {
                        return None;
                    }
                    Some((canon_key.clone(), repo_path.clone()))
                }
                Some(WatchdogAliasTarget::Blocked | WatchdogAliasTarget::Ambiguous) | None => None,
            }
        }
    }
}

fn collect_active_spawn_keys(
    db: &Db,
    repo_index: &WatchdogRepoIndex,
) -> anyhow::Result<HashSet<(String, String)>> {
    let mut active_spawns: HashSet<(String, String)> = HashSet::new();
    for s in db.list_active_spawned_sessions()? {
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
    Ok(active_spawns)
}

/// Test-only deterministic synchronization hook invoked immediately after acquiring the shared
/// watchdog reservation and BEFORE writing to SQLite so concurrent patrol / manual dispatch races
/// can be verified deterministically without timing luck (L31-01 / M31-07).
#[cfg(test)]
struct PatrolReservePause {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

/// One deterministic Proactive Flow Watchdog patrol cycle:
/// 1. Cleans expired file leases (prevents silent lock deadlocks).
/// 2. Syncs `~/.equinox/urgent_inbox.json` (live mid-turn hook whispers).
/// 3. Flags stale spawned CLI sessions (>25 min stuck) across ALL active rows.
/// 4. Proactively auto-wakes idle target providers with unanswered peer missions (>8m unread),
///    validating live checkout directories, separating batches by sender, and atomically
///    reserving `(to_provider, canonical_checkout_key)` across concurrent patrols and manual spawns.
pub async fn run_watchdog_patrol_once(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
) {
    #[cfg(test)]
    {
        run_watchdog_patrol_with_pause(db, cfg, engine, tx, None).await;
    }
    #[cfg(not(test))]
    {
        run_watchdog_patrol_impl(db, cfg, engine, tx).await;
    }
}

#[cfg(test)]
async fn run_watchdog_patrol_with_pause(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    pause_after_reserve: Option<PatrolReservePause>,
) {
    run_watchdog_patrol_core(db, cfg, engine, tx, pause_after_reserve).await;
}

#[cfg(not(test))]
async fn run_watchdog_patrol_impl(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
) {
    run_watchdog_patrol_core(db, cfg, engine, tx, None::<()>).await;
}

#[cfg(test)]
type PauseArg = Option<PatrolReservePause>;
#[cfg(not(test))]
type PauseArg = Option<()>;

async fn run_watchdog_patrol_core(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    pause_after_reserve: PauseArg,
) {
    let now = Utc::now();
    let pruned = db.prune_expired_leases().unwrap_or(0);
    let _urgent_n = sync_urgent_inbox_disk_cache(db);

    // M30-06 + M32-05 + M33-03 + M34-02 + M34-03 + CL-L34-01 + L39-01: Transactional timeout
    // recovery across ALL active states (`running` >25m, `dispatched_to_app` >45m, `queued` >60m).
    // Fails CLOSED if SQLite active-session lookup fails!
    let active_for_expiry = match db.list_active_spawned_sessions() {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "Watchdog aborted patrol: failed to load active spawned sessions");
            return;
        }
    };
    for s in active_for_expiry {
        match db.expire_stale_spawned_session_atomic(&s.id, now) {
            Ok(Some(exp)) => {
                tracing::warn!(
                    session_id = %exp.id,
                    mode = %exp.mode,
                    prior_status = %exp.prior_status,
                    revoked_count = exp.revoked_msg_ids.len(),
                    "Watchdog expired stale spawned session"
                );
                restore_uncollected_delivery_eligibility(
                    &exp.target_provider,
                    &exp.checkout_canon_key,
                    &exp.revoked_msg_ids,
                );
            }
            Ok(None) => {}
            Err(e) => {
                tracing::error!(
                    session_id = %s.id,
                    error = %e,
                    "Watchdog aborted patrol: SQL error during stale-session expiration"
                );
                return;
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
    // M29-03 + M30-02 + M30-06 + M31-02: Build authoritative `WatchdogRepoIndex` FIRST across Agora,
    // Leases, ALL distinct Work Orders (uncapped!), and ALL active spawned sessions!
    let mut working_providers_by_project: HashSet<(String, String)> = HashSet::new();
    let mut active_providers_any_project: HashSet<String> = HashSet::new();
    let mut repo_index = WatchdogRepoIndex::default();
    let mut pending_working_agora: Vec<(String, Option<String>, String)> = Vec::new();
    // H36-01 + M36-07 + M37-03: Fail CLOSED if durable checkout history cannot be loaded —
    // never perform autonomous watchdog routing without reliable checkout boundaries!
    let known_rows = match db.list_known_checkouts() {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(
                error = %e,
                "Watchdog aborted autonomous routing: failed to load durable known_checkouts"
            );
            return;
        }
    };
    for rec in &known_rows {
        repo_index.index_known_checkout(rec);
    }
    if let Some(hit) = crate::warm_cache::get("agora") {
        if let Ok(ag) = serde_json::from_value::<crate::agora::AgoraSnapshot>(hit.value) {
            for proj in ag.projects {
                if let Some(ref rp) = proj.repo_path {
                    if let Err(e) = db.record_known_checkout(rp, Some(&proj.project)) {
                        // M38-06: Fail CLOSED when Agora checkout history cannot be persisted!
                        tracing::error!(repo_path = %rp, error = %e, "Watchdog aborted autonomous routing: failed to persist Agora known_checkout");
                        return;
                    }
                    repo_index.index_repo(Some(&proj.project), rp);
                }
                for s in proj.sessions {
                    if let Some(ref rp) = s.repo_path {
                        if !rp.trim().is_empty() {
                            if let Err(e) = db.record_known_checkout(rp, Some(&proj.project)) {
                                tracing::error!(repo_path = %rp, error = %e, "Watchdog aborted autonomous routing: failed to persist Agora session known_checkout");
                                return;
                            }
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

    // Signal 2 (L39-01 fail-closed): Active leases give both authoritative repo_path AND recent provider liveness!
    let mut pending_working_leases: Vec<(String, String)> = Vec::new();
    let leases = match db.list_active_leases(None) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "Watchdog aborted autonomous routing: failed to load active leases");
            return;
        }
    };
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

    // Signal 3 (M31-02 + L39-01 fail-closed): ALL distinct work-order repos + ALL active spawned sessions
    let wo_repos = match db.list_distinct_work_order_repo_paths() {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "Watchdog aborted autonomous routing: failed to load work_orders repo paths");
            return;
        }
    };
    for rp in wo_repos {
        if !rp.trim().is_empty() {
            repo_index.index_repo(None, &rp);
        }
    }
    let active_sessions_for_index = match db.list_active_spawned_sessions() {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "Watchdog aborted autonomous routing: failed to load active spawned sessions for index");
            return;
        }
    };
    for s in active_sessions_for_index {
        if !s.repo_path.trim().is_empty() {
            repo_index.index_repo(Some(&s.project), &s.repo_path);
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

    // Signal 4 (L39-01 fail-closed): Recent messages sent by a provider (<=8m) mean it is actively conversing
    let recent_all = match db.list_agent_messages(None, false, 40) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "Watchdog aborted autonomous routing: failed to load recent agent messages");
            return;
        }
    };
    for m in recent_all {
        if !is_peer_provider(&m.from_provider) || is_synthetic_dispatch_subject(&m.subject) {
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

    // Signal 5 (L39-01 fail-closed): Recent telemetry events (<=4m) confirm live provider activity
    let events = match db.list_events(40) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "Watchdog aborted autonomous routing: failed to load recent telemetry events");
            return;
        }
    };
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

    // M31-06 + H38-01 + H38-03: Fetch ALL unread messages within the 4-hour eligibility window
    // WITH persisted `(checkout_canon_key, checkout_requires_git)` AND excluding durable
    // `message_deliveries` so restarts NEVER duplicate deliveries and collapsed child messages
    // NEVER reroute onto an ancestor checkout!
    let window_cutoff = (now - chrono::Duration::seconds(AUTO_WAKE_MAX_AGE_SECS + 60)).to_rfc3339();
    let unread = match db.list_unread_agent_messages_for_watchdog(&window_cutoff) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "Watchdog aborted autonomous routing: failed to load unread messages");
            return;
        }
    };
    let mut grouped: HashMap<(String, String), (String, Vec<crate::db::WatchdogCandidateMessage>)> =
        HashMap::new();
    for cand in unread {
        let m = &cand.msg;
        if m.status != "unread" || !is_peer_provider(&m.from_provider) {
            continue;
        }
        if is_non_actionable_subject(&m.subject) {
            continue;
        }
        let from_p = norm_provider(&m.from_provider);
        let to_p = norm_provider(&m.to_provider);
        if !matches!(to_p.as_str(), "claude" | "codex" | "gemini") || from_p == to_p {
            continue;
        }
        // H41-03: Explicitly rearmed missions carry a fresh `rearmed_at_ns` timestamp so they
        // regain immediate Watchdog eligibility (even if original `created_at` exceeded 4h!)
        // without mutating original message chronology!
        let eligible_age = if let Some(r_ns) = cand.rearmed_at_ns {
            let now_ns = now.timestamp_nanos_opt().unwrap_or(0);
            let rearm_age_secs = now_ns.saturating_sub(r_ns) / 1_000_000_000;
            (0..=AUTO_WAKE_MAX_AGE_SECS).contains(&rearm_age_secs)
        } else {
            let age = chrono::DateTime::parse_from_rfc3339(&m.created_at)
                .map(|dt| (now - dt.with_timezone(&Utc)).num_seconds())
                .unwrap_or(0);
            (AUTO_WAKE_MIN_AGE_SECS..=AUTO_WAKE_MAX_AGE_SECS).contains(&age)
        };
        if !eligible_age {
            continue;
        }
        // H32-01 + H33-02 + H34-01 + M33-05 + H38-01 + H39-03: Enforce persisted message checkout
        // state & identity BEFORE repository index resolution so a malformed/collapsed nested
        // checkout NEVER redirects onto an ancestor repo even when `.git` was later removed!
        if cand.checkout_state.as_deref() == Some("unresolved_invalid") {
            continue;
        }
        if m.project.contains('/') || m.project.contains('\\') {
            if let Some(pck) = cand.checkout_canon_key.as_deref().filter(|s| !s.trim().is_empty()) {
                if !crate::config::validate_persisted_session_checkout(
                    &m.project,
                    Some(pck),
                    cand.checkout_requires_git,
                ) {
                    continue;
                }
            } else if cand.checkout_state.as_deref() == Some("pending_missing") {
                // M40-02: Reject symlink/junction leaf redirection on recreated missing checkouts!
                if !crate::config::path_resolves_without_leaf_redirect(Path::new(&m.project)) {
                    continue;
                }
                let Ok((live_ck, _)) = crate::config::snapshot_checkout_identity_strict(&m.project)
                else {
                    continue;
                };
                if live_ck != crate::config::normalize_raw_dir_identity(&m.project) {
                    continue;
                }
            } else if cand.checkout_state.is_some()
                || !crate::config::validate_checkout_git_integrity(Path::new(&m.project))
            {
                continue;
            }
        }
        let Some((canon_key, repo_path)) = repo_index.resolve(&m.project) else {
            continue;
        };
        // H38-01: Verify resolved checkout matches the message's persisted/bound checkout identity!
        if let Some(pck) = cand.checkout_canon_key.as_deref().filter(|s| !s.trim().is_empty()) {
            if canon_key != pck {
                continue;
            }
        }
        if working_providers_by_project.contains(&(to_p.clone(), canon_key.clone()))
            || active_providers_any_project.contains(&to_p)
        {
            continue;
        }
        grouped
            .entry((to_p, canon_key))
            .or_insert_with(|| (repo_path, Vec::new()))
            .1
            .push(cand);
    }

    // M30-06 + M30-02 + L39-01: Query ALL active spawned sessions directly in SQLite (fail-closed!)
    let active_spawns = match collect_active_spawn_keys(db, &repo_index) {
        Ok(keys) => keys,
        Err(e) => {
            tracing::error!(error = %e, "Watchdog aborted autonomous routing: failed to collect active spawn keys");
            return;
        }
    };

    #[cfg(test)]
    let mut pause_slot = pause_after_reserve;
    #[cfg(not(test))]
    let _ = pause_after_reserve;

    for ((to_p, canon_key), (repo_path, cands)) in grouped {
        let wake_key = (to_p.clone(), canon_key.clone());
        if active_spawns.contains(&wake_key) {
            continue;
        }
        // H31-01: Reject missing or non-directory historical checkouts immediately BEFORE
        // reserving cooldown or promoting any message IDs (preserving retry eligibility)!
        if !Path::new(&repo_path).is_dir() {
            continue;
        }

        // M30-05 + M30-04 + M31-05: Atomically check cooldown + cross-patrol in-flight reservation,
        // select ONLY unpromoted messages from the OLDEST SINGLE SENDER (up to 4) so reply routing
        // & `requested_by` are 100% consistent while other senders' messages remain eligible!
        let reserved_batch: Option<Vec<crate::db::WatchdogCandidateMessage>> = {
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
                let mut unpromoted: Vec<crate::db::WatchdogCandidateMessage> = cands
                    .into_iter()
                    .filter(|c| !g.promoted_msg_ids.contains(&c.msg.id))
                    .collect();
                unpromoted.sort_by(|a, b| {
                    let a_ns = crate::db::parse_rfc3339_utc_nanos(&a.msg.created_at);
                    let b_ns = crate::db::parse_rfc3339_utc_nanos(&b.msg.created_at);
                    match (a_ns, b_ns) {
                        (Some(an), Some(bn)) => an.cmp(&bn),
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        (None, None) => a.msg.created_at.cmp(&b.msg.created_at),
                    }
                    .then_with(|| a.msg.id.cmp(&b.msg.id))
                });
                let batch: Vec<crate::db::WatchdogCandidateMessage> = if let Some(first_sender) =
                    unpromoted.first().map(|c| norm_provider(&c.msg.from_provider))
                {
                    unpromoted
                        .into_iter()
                        .filter(|c| norm_provider(&c.msg.from_provider) == first_sender)
                        .take(4)
                        .collect()
                } else {
                    Vec::new()
                };
                if batch.is_empty() {
                    None
                } else {
                    g.in_flight_wake_keys.insert(wake_key.clone());
                    Some(batch)
                }
            }
        };
        let Some(delivered_cands) = reserved_batch else {
            continue;
        };
        // RAII guard ensures `in_flight_wake_keys` ALWAYS rolls back on error, early continue, or drop!
        let mut reservation_guard = WakeReservationGuard::new(wake_key.clone());

        #[cfg(test)]
        if let Some(p) = pause_slot.take() {
            p.entered.notify_one();
            p.release.notified().await;
        }

        // Re-check live SQLite active spawns after acquiring the shared reservation (fail-closed!)
        let recheck_active = match collect_active_spawn_keys(db, &repo_index) {
            Ok(keys) => keys,
            Err(e) => {
                tracing::error!(error = %e, "Watchdog aborted dispatch: failed to re-check active spawn keys");
                continue;
            }
        };
        if recheck_active.contains(&wake_key) {
            continue;
        }

        // H33-02 + H38-01: Preserve and revalidate live checkout identity AND persisted message
        // checkout evidence for BOTH `repo_path` and every explicit origin path AFTER reservation!
        let explicit_origins: Vec<(String, Option<String>, Option<bool>)> = delivered_cands
            .iter()
            .filter(|c| c.msg.project.contains('/') || c.msg.project.contains('\\'))
            .map(|c| {
                (
                    c.msg.project.clone(),
                    c.checkout_canon_key.clone(),
                    c.checkout_requires_git,
                )
            })
            .collect();
        if !checkout_identity_intact(&repo_path, &canon_key, &explicit_origins) {
            continue;
        }

        let display_proj = Path::new(&repo_path)
            .file_name()
            .and_then(|s| s.to_str())
            .map(String::from)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                delivered_cands
                    .first()
                    .map(|c| c.msg.project.clone())
                    .unwrap_or_else(|| canon_key.clone())
            });
        let from_lbl = delivered_cands
            .first()
            .map(|c| norm_provider(&c.msg.from_provider))
            .unwrap_or_else(|| "watchdog".into());
        let delivered_ids: Vec<String> = delivered_cands.iter().map(|c| c.msg.id.clone()).collect();
        let combined_body: String = delivered_cands
            .iter()
            .map(|c| {
                format!(
                    "### [{}] {} (de {})\n{}",
                    c.msg.id, c.msg.subject, c.msg.from_provider, c.msg.body
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");

        let dispatch_res = spawn_provider_session_internal(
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
                    delivered_cands.len()
                ),
                prompt: format!(
                    "O Watchdog Proativo do Equinox detectou {} recado(s) não lido(s) enquanto você estava ocioso:\n\n{combined_body}\n\nExecute as instruções acima respeitando todas as travas (`equinox_get_context`) e responda ao remetente via `equinox_agent_send` usando exatamente `project=\"{}\"`.",
                    delivered_cands.len(),
                    repo_path
                ),
                keep_listening: true,
                allow_parallel: false,
            },
            delivered_ids.clone(),
            true,
            true,
            Some(&canon_key),
            &explicit_origins,
        )
        .await;

        // M30-04 + M30-05 + M35-01: Commit cooldown & promote ONLY when the dispatched session
        // is STILL live/trusted in SQLite AND has not been concurrently revoked!
        if let Ok(sess) = dispatch_res {
            let action_pt = format!(
                "Watchdog acordou {} para {} recado(s) de {} em {}",
                to_p.to_uppercase(),
                delivered_cands.len(),
                from_lbl.to_uppercase(),
                display_proj
            );
            let _ = commit_watchdog_dispatch_promotion(
                db,
                &sess,
                &wake_key,
                &delivered_ids,
                action_pt,
                &mut reservation_guard,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// M37-01: Creates realistic minimal Git administrative metadata (`HEAD` + `objects/`)!
    fn init_mock_git_repo(repo_dir: &Path) {
        let dot_git = repo_dir.join(".git");
        std::fs::create_dir_all(dot_git.join("objects")).unwrap();
        std::fs::write(dot_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    }

    /// M37-01: Creates realistic linked worktree administrative metadata (`HEAD` + `commondir` +
    /// `gitdir` back-pointer referencing `wt_dir/.git`, plus `wt_dir/.git` pointing to admin dir)!
    fn init_mock_linked_worktree(parent_repo: &Path, wt_dir: &Path, wt_name: &str) {
        init_mock_git_repo(parent_repo);
        std::fs::create_dir_all(wt_dir).unwrap();
        let admin_dir = parent_repo.join(".git").join("worktrees").join(wt_name);
        std::fs::create_dir_all(&admin_dir).unwrap();
        std::fs::write(admin_dir.join("HEAD"), "ref: refs/heads/wt\n").unwrap();
        std::fs::write(admin_dir.join("commondir"), "../..\n").unwrap();
        let wt_dot_git = wt_dir.join(".git");
        let wt_dot_git_abs = std::fs::canonicalize(wt_dir)
            .unwrap_or_else(|_| wt_dir.to_path_buf())
            .join(".git");
        std::fs::write(
            admin_dir.join("gitdir"),
            format!("{}\n", wt_dot_git_abs.to_string_lossy().replace('\\', "/")),
        )
        .unwrap();
        let admin_abs = std::fs::canonicalize(&admin_dir).unwrap_or(admin_dir);
        std::fs::write(
            &wt_dot_git,
            format!("gitdir: {}\n", admin_abs.to_string_lossy().replace('\\', "/")),
        )
        .unwrap();
    }

    /// H37-03 + H38-02: Claims a queued session atomically and returns its exclusive `claim_token`.
    fn claim_queued_session(db: &Db, id: &str) -> String {
        match db
            .collect_or_invalidate_queued_dispatch_atomic(id, &Utc::now().to_rfc3339())
            .unwrap()
        {
            crate::db::QueuedDispatchCheckResult::Valid(claimed) => claimed.claim_token,
            other => panic!("Expected Valid claimed dispatch for `{id}`, got {other:?}"),
        }
    }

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
        let repo_dir = dir.join("CitySim");
        std::fs::create_dir_all(&repo_dir).unwrap();
        let repo_s = repo_dir.to_string_lossy().to_string();
        let db = Db::open(&dir.join("test.db")).unwrap();
        let now = Utc::now().to_rfc3339();
        let s = SpawnedSession {
            id: "ses_123456".into(),
            target_provider: "gemini".into(),
            requested_by: "codex".into(),
            model: Some("gemini-4-neon-xhigh".into()),
            repo_path: repo_s,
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
            delivery_trusted: false,
        };
        db.insert_spawned_session(&s).unwrap();
        let q = db.list_queued_dispatches(Some("gemini"), 10).unwrap();
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].id, "ses_123456");

        let (tx, _) = broadcast::channel::<String>(8);
        let tok = claim_queued_session(&db, "ses_123456");
        let acked = ack_spawned_session(
            &db,
            &tx,
            "ses_123456",
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: Some("conv_999".into()),
                output_summary: Some("Aberta no Antigravity".into()),
                error: None,
                claim_token: Some(tok),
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
            session_outcome: None,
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
            session_outcome: None,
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
            session_outcome: None,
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
            session_outcome: None,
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
            session_outcome: None,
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
            session_outcome: None,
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
                allow_parallel: false,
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
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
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
            session_outcome: None,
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
            session_outcome: None,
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
                delivery_trusted: false,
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
                session_outcome: None,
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
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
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
            delivery_trusted: false,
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
            session_outcome: None,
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
            session_outcome: None,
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
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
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
            session_outcome: None,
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
            session_outcome: None,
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

        // 3) Relay claims & dispatches `spawns[0]`, then Codex replies with collector claim_token
        let tok_m30 = claim_queued_session(&db, &spawns[0].id);
        let _ = ack_spawned_session(
            &db,
            &tx,
            &spawns[0].id,
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: Some("conv_m30".into()),
                output_summary: None,
                error: None,
                claim_token: Some(tok_m30.clone()),
            },
        )
        .unwrap();
        let acked = db
            .ack_replied_peer_messages_for_thread_at_with_token(
                "codex",
                "claude",
                &global_path,
                Some(&spawns[0].id),
                None,
                None,
                Some(&tok_m30),
            )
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
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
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
                session_outcome: None,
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
                delivery_trusted: false,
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

        // Once the first spawn is claimed and completes (`succeeded`), the 5th overflow message MUST be delivered!
        let first_done = spawns_1[0].clone();
        let tok_m30_4 = claim_queued_session(&db, &first_done.id);
        let _ = ack_spawned_session(
            &db,
            &tx,
            &first_done.id,
            AckSpawnedSessionReq {
                status: "succeeded".into(),
                external_session_id: Some("conv_m30_4".into()),
                output_summary: Some("Done".into()),
                error: None,
                claim_token: Some(tok_m30_4.clone()),
            },
        )
        .unwrap();
        // Verify authenticated reply to session 1 acknowledges ONLY messages 1..4, keeping msg_batch_5 unread!
        assert_eq!(
            db.ack_replied_peer_messages_for_thread_at_with_token(
                "codex",
                "claude",
                &repo_path,
                Some(&first_done.id),
                None,
                None,
                Some(&tok_m30_4),
            )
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
            session_outcome: None,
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

    #[tokio::test]
    async fn h31_01_missing_checkout_rejected_preserving_retry_eligibility() {
        let base = std::env::temp_dir().join(format!("eq_h31_01_{}", &Uuid::new_v4().simple().to_string()[..8]));
        let missing_dir = base.join("deleted_checkout");
        std::fs::create_dir_all(&base).unwrap();
        let missing_str = missing_dir.to_string_lossy().to_string();
        let db = Db::open(&base.join("h31_01.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _rx) = broadcast::channel::<String>(16);

        // 1) Direct autonomous CLI invocation MUST fail closed specifically on the missing
        //    checkout directory guard EVEN when a real executable is configured (L32-02)!
        let mut cfg_real_bin = cfg.clone();
        cfg_real_bin.providers.codex_bin = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let cli_err = providers::run_autonomous_provider_session(
            &cfg_real_bin,
            "codex",
            None,
            &missing_str,
            "edit",
        )
        .await
        .expect_err("H31-01/L32-02: Autonomous CLI runner MUST reject missing checkout directory!");
        assert_eq!(
            cli_err.to_string(),
            format!(
                "Diretório de checkout ausente ou inválido (`{missing_str}`) — execução autônoma abortada."
            ),
            "L32-02 / L33-01: Expected exact missing-checkout error message!"
        );

        // 2) Manual spawn MUST fail closed without inserting any row!
        assert!(
            spawn_provider_session(
                db.clone(),
                cfg.clone(),
                engine.clone(),
                tx.clone(),
                SpawnSessionReq {
                    target_provider: "codex".into(),
                    requested_by: "claude".into(),
                    model: None,
                    repo_path: missing_str.clone(),
                    project: None,
                    title: "Missing dir test".into(),
                    prompt: "Do work".into(),
                    keep_listening: false,
                    allow_parallel: false,
                },
            )
            .await
            .is_err()
        );
        assert!(db.list_spawned_sessions(10).unwrap().is_empty());

        // 3) Watchdog patrol with historical work order for a deleted checkout MUST skip dispatch
        //    AND preserve full retry eligibility when the checkout reappears!
        let ten_mins_ago = (Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
        let _ = worker::create_work_order(
            &db,
            &cfg,
            DispatchWorkOrderReq {
                title: "Historical WO".into(),
                spec: "spec".into(),
                repo_path: missing_str.clone(),
                files_hint: vec![],
                verify_cmd: None,
                use_worktree: Some(false),
                requested_by: "claude".into(),
                max_steps: None,
                escalate_to: None,
                target_engine: Some("local".into()),
            },
        )
        .unwrap();
        db.insert_agent_message(&AgentMessage {
            id: "msg_h31_retry".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: missing_str.clone(),
            subject: "Task for missing checkout".into(),
            body: "Wait until directory exists".into(),
            thread_id: "thr_h31".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: ten_mins_ago,
        })
        .unwrap();

        run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
        assert!(
            db.list_spawned_sessions(10).unwrap().is_empty(),
            "H31-01: Watchdog MUST NOT spawn against missing checkout directory!"
        );
        assert!(
            !state().lock().unwrap().promoted_msg_ids.contains("msg_h31_retry"),
            "H31-01: Skipped message MUST remain unpromoted for retry!"
        );

        // Now recreate the checkout directory -> next patrol delivers cleanly!
        std::fs::create_dir_all(&missing_dir).unwrap();
        run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
        let spawns = db.list_spawned_sessions(10).unwrap();
        assert_eq!(spawns.len(), 1);
        assert_eq!(spawns[0].delivered_msg_ids, vec!["msg_h31_retry".to_string()]);

        drop(db);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn m31_02_03_04_05_06_07_and_l31_01_02_comprehensive_watchdog_and_ack_regressions() {
        let base = std::env::temp_dir().join(format!("eq_c32_{}", &Uuid::new_v4().simple().to_string()[..8]));
        let left_app = base.join("left").join("App");
        let right_app = base.join("right").join("App");
        let global_dir = base.join("global");
        let work_dir = base.join("WorkRepo");
        for d in [&left_app, &right_app, &global_dir, &work_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let left_s = left_app.to_string_lossy().to_string();
        let right_s = right_app.to_string_lossy().to_string();
        let global_s = global_dir.to_string_lossy().to_string();
        let work_s = work_dir.to_string_lossy().to_string();

        let db = Db::open(&base.join("c32.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _rx) = broadcast::channel::<String>(16);

        // L31-02: Schema parity — `work_orders` MUST NOT contain `delivered_msg_ids`, `spawned_sessions` MUST!
        {
            let distinct = db.list_distinct_work_order_repo_paths().unwrap();
            assert!(distinct.is_empty());
            let raw_conn = rusqlite::Connection::open(base.join("c32.db")).unwrap();
            let wo_cols: Vec<String> = raw_conn
                .prepare("PRAGMA table_info(work_orders)")
                .unwrap()
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .filter_map(|x| x.ok())
                .collect();
            let ss_cols: Vec<String> = raw_conn
                .prepare("PRAGMA table_info(spawned_sessions)")
                .unwrap()
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .filter_map(|x| x.ok())
                .collect();
            assert!(!wo_cols.iter().any(|c| c == "delivered_msg_ids"));
            assert!(ss_cols.iter().any(|c| c == "delivered_msg_ids"));
        }

        // M31-02: 1 older running `/left/App` WO behind 45 newer `/right/App` WOs MUST still mark `App` Ambiguous,
        // AND `"global"` sentinel MUST NEVER resolve to a checkout named `global`!
        let _ = worker::create_work_order(
            &db,
            &cfg,
            DispatchWorkOrderReq {
                title: "Left WO".into(),
                spec: "s".into(),
                repo_path: left_s.clone(),
                files_hint: vec![],
                verify_cmd: None,
                use_worktree: Some(false),
                requested_by: "claude".into(),
                max_steps: None,
                escalate_to: None,
                target_engine: Some("local".into()),
            },
        )
        .unwrap();
        for i in 0..45 {
            let _ = worker::create_work_order(
                &db,
                &cfg,
                DispatchWorkOrderReq {
                    title: format!("Right WO {i}"),
                    spec: "s".into(),
                    repo_path: right_s.clone(),
                    files_hint: vec![],
                    verify_cmd: None,
                    use_worktree: Some(false),
                    requested_by: "claude".into(),
                    max_steps: None,
                    escalate_to: None,
                    target_engine: Some("local".into()),
                },
            )
            .unwrap();
        }
        let _ = worker::create_work_order(
            &db,
            &cfg,
            DispatchWorkOrderReq {
                title: "Global folder WO".into(),
                spec: "s".into(),
                repo_path: global_s.clone(),
                files_hint: vec![],
                verify_cmd: None,
                use_worktree: Some(false),
                requested_by: "claude".into(),
                max_steps: None,
                escalate_to: None,
                target_engine: Some("local".into()),
            },
        )
        .unwrap();
        let ten_mins_ago = (Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
        db.insert_agent_message(&AgentMessage {
            id: "msg_m31_02_ambig".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: "App".into(),
            subject: "Ambiguous behind 45 WOs".into(),
            body: "Must decline".into(),
            thread_id: "thr_m31_02a".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: ten_mins_ago.clone(),
        })
        .unwrap();
        db.insert_agent_message(&AgentMessage {
            id: "msg_m31_02_global".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: "global".into(),
            subject: "Default global sentinel".into(),
            body: "Must NOT route to /repos/global".into(),
            thread_id: "thr_m31_02g".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: ten_mins_ago.clone(),
        })
        .unwrap();
        run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
        assert!(
            db.list_spawned_sessions(10).unwrap().is_empty(),
            "M31-02: Both ambiguous `App` (behind 45 WOs) and `global` sentinel MUST be declined!"
        );

        // M31-06: 125 newer `read` messages + 45 newer unread ACK receipts MUST NOT starve 1 eligible
        // message for `work_s`, AND M31-05 mixed senders (claude + gemini) MUST separate batches!
        let _ = worker::create_work_order(
            &db,
            &cfg,
            DispatchWorkOrderReq {
                title: "WorkRepo WO".into(),
                spec: "s".into(),
                repo_path: work_s.clone(),
                files_hint: vec![],
                verify_cmd: None,
                use_worktree: Some(false),
                requested_by: "claude".into(),
                max_steps: None,
                escalate_to: None,
                target_engine: Some("local".into()),
            },
        )
        .unwrap();
        let t_base = Utc::now() - chrono::Duration::minutes(25);
        db.insert_agent_message(&AgentMessage {
            id: "msg_sender_claude".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: work_s.clone(),
            subject: "Claude mission".into(),
            body: "From Claude".into(),
            thread_id: "thr_mix_c".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t_base.to_rfc3339(),
        })
        .unwrap();
        db.insert_agent_message(&AgentMessage {
            id: "msg_sender_gemini".into(),
            from_provider: "gemini".into(),
            to_provider: "codex".into(),
            project: work_s.clone(),
            subject: "Gemini mission".into(),
            body: "From Gemini".into(),
            thread_id: "thr_mix_g".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: (t_base + chrono::Duration::seconds(30)).to_rfc3339(),
        })
        .unwrap();
        for i in 0..125 {
            db.insert_agent_message(&AgentMessage {
                id: format!("msg_read_noise_{i:03}"),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: work_s.clone(),
                subject: format!("Old read {i}"),
                body: "noise".into(),
                thread_id: format!("thr_rn_{i}"),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "read".into(),
                created_at: (Utc::now() - chrono::Duration::minutes(12) + chrono::Duration::seconds(i as i64))
                    .to_rfc3339(),
            })
            .unwrap();
        }
        for i in 0..45 {
            db.insert_agent_message(&AgentMessage {
                id: format!("msg_ack_noise_{i:02}"),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: work_s.clone(),
                subject: format!("[Wave] ACK receipt #{i}"),
                body: "ack".into(),
                thread_id: format!("thr_an_{i}"),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: (Utc::now() - chrono::Duration::minutes(10) + chrono::Duration::seconds(i as i64))
                    .to_rfc3339(),
            })
            .unwrap();
        }

        // L31-01: TRUE overlapping concurrent patrols using a deterministic Notify pause right
        // inside the shared reservation window on independently spawned Tokio tasks!
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let db1 = db.clone();
        let cfg1 = cfg.clone();
        let eng1 = engine.clone();
        let tx1 = tx.clone();
        let pause = PatrolReservePause {
            entered: entered.clone(),
            release: release.clone(),
        };
        let t1 = tokio::spawn(async move {
            run_watchdog_patrol_with_pause(&db1, &cfg1, &eng1, &tx1, Some(pause)).await;
        });
        // Wait until Task 1 deterministically holds `in_flight_wake_keys`!
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("L31-01: Task 1 must enter shared reservation boundary");
        // Run Task 2 independently while Task 1 is STILL holding the live reservation!
        let db2 = db.clone();
        let cfg2 = cfg.clone();
        let eng2 = engine.clone();
        let tx2 = tx.clone();
        let t2 = tokio::spawn(async move {
            run_watchdog_patrol_with_pause(&db2, &cfg2, &eng2, &tx2, None).await;
        });
        t2.await.unwrap();
        assert!(
            db.list_active_spawned_sessions().unwrap().is_empty(),
            "L31-01: Overlapping Task 2 MUST see Task 1's live reservation and spawn 0 sessions!"
        );
        // Release Task 1 -> finishes cleanly and spawns EXACTLY 1 session for `claude` ONLY (M31-05)!
        release.notify_one();
        t1.await.unwrap();

        let active1 = db.list_active_spawned_sessions().unwrap();
        assert_eq!(active1.len(), 1, "M31-06 + L31-01: Exactly 1 spawn must be created!");
        assert_eq!(active1[0].requested_by, "claude");
        assert_eq!(
            active1[0].delivered_msg_ids,
            vec!["msg_sender_claude".to_string()],
            "M31-05: Mixed-sender batch MUST deliver ONLY claude's message first, leaving gemini unpromoted!"
        );
        assert!(!state().lock().unwrap().promoted_msg_ids.contains("msg_sender_gemini"));

        // M31-03 + M31-04:
        // (a) Reply referencing Session 1's `thread_id` while claiming a DIFFERENT checkout (`right_s`)
        //     MUST acknowledge 0 messages (fail closed in BOTH immediate ack AND sweep)!
        assert_eq!(
            db.ack_replied_peer_messages_for_thread("codex", "claude", &right_s, Some(&active1[0].id))
                .unwrap(),
            0,
            "M31-03: Reply claiming wrong checkout MUST NOT ack Session 1's delivered message!"
        );
        // (b) Synthetic failure notification `[Falha ...]` MUST NOT wipe unrelated messages on `work_s`!
        let _ = orchestrator::send_agent_message(
            &db,
            &tx,
            SendAgentMsgReq {
                from_provider: "codex".into(),
                to_provider: "claude".into(),
                project: Some(work_s.clone()),
                subject: format!("[Falha {}] Falhou", active1[0].id),
                body: "boom".into(),
                thread_id: Some(active1[0].id.clone()),
                kind: None,
                session_outcome: None,
                session_claim_token: None,
            },
        )
        .unwrap();
        let _ = sweep_replied_peer_messages(&db);
        // L32-02: Assert IMMEDIATELY after `[Falha ...]` + sweep (BEFORE sending any valid reply!)
        // that BOTH delivered `msg_sender_claude` AND undelivered `msg_sender_gemini` remain unread!
        let after_failure_ids: HashSet<String> = db
            .list_unread_agent_messages_since(&t_base.to_rfc3339())
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(
            after_failure_ids.contains("msg_sender_claude"),
            "L32-02 / M31-04: Synthetic `[Falha ...]` MUST NOT prematurely ack msg_sender_claude!"
        );
        assert!(
            after_failure_ids.contains("msg_sender_gemini"),
            "L32-02 / M31-04: Synthetic `[Falha ...]` MUST NOT prematurely ack msg_sender_gemini!"
        );
        // (c) Claim & dispatch `active1[0]` before replying (H40-02: uncollected `queued` sessions
        //     never ack!), then reply with surrounding whitespace around valid `thread_id` ->
        //     acknowledges ONLY `msg_sender_claude`, keeping `msg_sender_gemini` unread even after sweep!
        let tok_act1 = claim_queued_session(&db, &active1[0].id);
        let _ = ack_spawned_session(
            &db,
            &tx,
            &active1[0].id,
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: Some("conv_act1".into()),
                output_summary: None,
                error: None,
                claim_token: Some(tok_act1.clone()),
            },
        )
        .unwrap();
        let reply_msg = orchestrator::send_agent_message(
            &db,
            &tx,
            SendAgentMsgReq {
                from_provider: "codex".into(),
                to_provider: "claude".into(),
                project: Some(work_s.clone()),
                subject: "Done Claude task".into(),
                body: "Completed".into(),
                thread_id: Some(format!("  {}  ", active1[0].id)),
                kind: None,
                session_outcome: None,
                session_claim_token: Some(tok_act1),
            },
        )
        .unwrap();
        assert_eq!(reply_msg.thread_id, active1[0].id, "M31-04: thread_id must be trimmed at ingestion!");
        let _ = sweep_replied_peer_messages(&db);
        let remaining_ids: HashSet<String> = db
            .list_unread_agent_messages_since(&t_base.to_rfc3339())
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(!remaining_ids.contains("msg_sender_claude"));
        assert!(
            remaining_ids.contains("msg_sender_gemini"),
            "M31-04 + M31-05: Gemini's undelivered message MUST stay unread after Claude reply + sweep!"
        );

        // (d) M31-04 synthetic queued `[Spawn]` reverse-direction safety check:
        //     `spawn_provider_session` (`claude -> codex`) emits `[Spawn {sid}]` at Utc::now() —
        //     it MUST NOT implicitly ack a reverse-direction unread `codex -> claude` message!
        let m31_04_rev_dir = base.join("M3104RevRepo");
        std::fs::create_dir_all(&m31_04_rev_dir).unwrap();
        let m31_04_rev_s = m31_04_rev_dir.to_string_lossy().to_string();
        let db04_rev = Db::open(&base.join("m31_04_rev.db")).unwrap();
        db04_rev
            .insert_agent_message(&AgentMessage {
                id: "msg_reverse_unread".into(),
                from_provider: "codex".into(),
                to_provider: "claude".into(),
                project: m31_04_rev_s.clone(),
                subject: "Question for Claude".into(),
                body: "Keep unread".into(),
                thread_id: "thr_rev".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: (t_base + chrono::Duration::seconds(90)).to_rfc3339(),
            })
            .unwrap();
        let _rev_spawn = spawn_provider_session(
            db04_rev.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: m31_04_rev_s.clone(),
                project: None,
                title: "Queued spawn".into(),
                prompt: "Run task".into(),
                keep_listening: false,
                allow_parallel: false,
            },
        )
        .await
        .unwrap();
        let _ = sweep_replied_peer_messages(&db04_rev);
        assert!(
            db04_rev
                .list_agent_messages(Some("claude"), true, 10)
                .unwrap()
                .iter()
                .any(|m| m.id == "msg_reverse_unread"),
            "M31-04: Synthetic queued `[Spawn]` notification MUST NOT ack reverse-direction messages!"
        );

        // (e) M31-04 untrimmed-thread_id parity check:
        //     5 messages on a clean checkout -> 4 delivered -> raw DB reply with untrimmed thread_id
        //     plus `sweep_replied_peer_messages` MUST leave the 5th undelivered message unread!
        let m31_04_dir = base.join("M3104Repo");
        std::fs::create_dir_all(&m31_04_dir).unwrap();
        let m31_04_s = m31_04_dir.to_string_lossy().to_string();
        let db04 = Db::open(&base.join("m31_04.db")).unwrap();
        let _ = worker::create_work_order(
            &db04,
            &cfg,
            DispatchWorkOrderReq {
                title: "M3104 WO".into(),
                spec: "s".into(),
                repo_path: m31_04_s.clone(),
                files_hint: vec![],
                verify_cmd: None,
                use_worktree: Some(false),
                requested_by: "claude".into(),
                max_steps: None,
                escalate_to: None,
                target_engine: Some("local".into()),
            },
        )
        .unwrap();
        for idx in 1..=5 {
            db04.insert_agent_message(&AgentMessage {
                id: format!("msg_m04_{idx}"),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: m31_04_s.clone(),
                subject: format!("Order {idx}"),
                body: format!("Step {idx}"),
                thread_id: format!("thr_m04_{idx}"),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: (t_base + chrono::Duration::seconds(idx as i64 * 10)).to_rfc3339(),
            })
            .unwrap();
        }
        run_watchdog_patrol_once(&db04, &cfg, &engine, &tx).await;
        let s04 = db04.list_active_spawned_sessions().unwrap();
        assert_eq!(s04.len(), 1);
        assert_eq!(s04[0].delivered_msg_ids.len(), 4);
        drop(db04_rev);
        let tok_s04 = claim_queued_session(&db04, &s04[0].id);
        let _ = ack_spawned_session(
            &db04,
            &tx,
            &s04[0].id,
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: Some("conv_s04".into()),
                output_summary: None,
                error: None,
                claim_token: Some(tok_s04.clone()),
            },
        )
        .unwrap();
        // Insert a reply with surrounding whitespace around `thread_id` directly + authenticated ack -> 5th stays unread!
        db04.insert_agent_message(&AgentMessage {
            id: "msg_m04_reply_padded".into(),
            from_provider: "codex".into(),
            to_provider: "claude".into(),
            project: m31_04_s.clone(),
            subject: "Batch 1 done".into(),
            body: "Finished 1..4".into(),
            thread_id: format!("  {}  ", s04[0].id),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: Utc::now().to_rfc3339(),
        })
        .unwrap();
        let _ = db04
            .ack_replied_peer_messages_for_thread_at_with_token(
                "codex",
                "claude",
                &m31_04_s,
                Some(&format!("  {}  ", s04[0].id)),
                None,
                Some("msg_m04_reply_padded"),
                Some(&tok_s04),
            )
            .unwrap();
        let _ = sweep_replied_peer_messages(&db04);
        let unread_codex_04: Vec<String> = db04
            .list_agent_messages(Some("codex"), true, 20)
            .unwrap()
            .into_iter()
            .filter(|m| m.id.starts_with("msg_m04_"))
            .map(|m| m.id)
            .collect();
        assert_eq!(
            unread_codex_04,
            vec!["msg_m04_5".to_string()],
            "M31-04: Untrimmed thread_id immediate ack + sweep MUST preserve undelivered 5th message!"
        );

        // M31-07: Deterministic race between paused Watchdog and concurrent manual dispatch on clean DB!
        let race_dir = base.join("RaceRepo");
        std::fs::create_dir_all(&race_dir).unwrap();
        let race_s = race_dir.to_string_lossy().to_string();
        let db_r = Db::open(&base.join("m31_07.db")).unwrap();
        let _ = worker::create_work_order(
            &db_r,
            &cfg,
            DispatchWorkOrderReq {
                title: "Race WO".into(),
                spec: "s".into(),
                repo_path: race_s.clone(),
                files_hint: vec![],
                verify_cmd: None,
                use_worktree: Some(false),
                requested_by: "claude".into(),
                max_steps: None,
                escalate_to: None,
                target_engine: Some("local".into()),
            },
        )
        .unwrap();
        db_r.insert_agent_message(&AgentMessage {
            id: "msg_race_gemini".into(),
            from_provider: "gemini".into(),
            to_provider: "codex".into(),
            project: race_s.clone(),
            subject: "Race task".into(),
            body: "Coordinate manual vs watchdog".into(),
            thread_id: "thr_race".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t_base.to_rfc3339(),
        })
        .unwrap();
        let entered_m = Arc::new(tokio::sync::Notify::new());
        let release_m = Arc::new(tokio::sync::Notify::new());
        let db_w = db_r.clone();
        let cfg_w = cfg.clone();
        let eng_w = engine.clone();
        let tx_w = tx.clone();
        let pause_m = PatrolReservePause {
            entered: entered_m.clone(),
            release: release_m.clone(),
        };
        let tw = tokio::spawn(async move {
            run_watchdog_patrol_with_pause(&db_w, &cfg_w, &eng_w, &tx_w, Some(pause_m)).await;
        });
        tokio::time::timeout(Duration::from_secs(5), entered_m.notified())
            .await
            .expect("M31-07: Watchdog must enter reservation pause");
        // While watchdog holds reservation BEFORE DB insert:
        // (1) Default manual spawn (`allow_parallel=false`) is blocked by shared reservation!
        assert!(
            spawn_provider_session(
                db_r.clone(),
                cfg.clone(),
                engine.clone(),
                tx.clone(),
                SpawnSessionReq {
                    target_provider: "codex".into(),
                    requested_by: "dashboard".into(),
                    model: None,
                    repo_path: race_s.clone(),
                    project: None,
                    title: "Default manual blocked".into(),
                    prompt: "Should conflict".into(),
                    keep_listening: false,
                    allow_parallel: false,
                },
            )
            .await
            .is_err(),
            "M31-07: Default manual spawn MUST respect shared in-flight reservation!"
        );
        // (2) Explicit parallel manual spawn (`allow_parallel=true`) commits to SQLite...
        let manual_sess = spawn_provider_session(
            db_r.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "codex".into(),
                requested_by: "dashboard".into(),
                model: None,
                repo_path: race_s.clone(),
                project: None,
                title: "Intentional parallel manual".into(),
                prompt: "Manual override".into(),
                keep_listening: false,
                allow_parallel: true,
            },
        )
        .await
        .unwrap();
        // ...and resuming Watchdog detects the active manual session atomically and aborts without duplicating!
        release_m.notify_one();
        tw.await.unwrap();
        let active_after_race = db_r.list_active_spawned_sessions().unwrap();
        assert_eq!(
            active_after_race.len(),
            1,
            "M31-07: Watchdog MUST NOT insert duplicate active session after concurrent manual spawn!"
        );
        assert_eq!(active_after_race[0].id, manual_sess.id);
        assert!(
            !state().lock().unwrap().promoted_msg_ids.contains("msg_race_gemini"),
            "M31-07: Aborted watchdog dispatch MUST roll back without promoting msg_race_gemini!"
        );

        drop(db);
        drop(db04);
        drop(db_r);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn h32_01_deleted_nested_worktree_never_redirects_to_parent_git_repo() {
        let base = std::env::temp_dir().join(format!("eq_h32_01_{}", &Uuid::new_v4().simple().to_string()[..8]));
        let parent_repo = base.join("ParentRepo");
        init_mock_git_repo(&parent_repo);
        let parent_s = parent_repo.to_string_lossy().to_string();
        let deleted_nested = parent_repo.join(".claude").join("worktrees").join("__cycle33_deleted__");
        let deleted_s = deleted_nested.to_string_lossy().to_string();
        assert!(!deleted_nested.exists());

        // 1) `resolve_git_toplevel_path` + `canonical_repo_key` MUST NOT fold the missing nested
        //    worktree into its live parent Git repository!
        assert!(
            crate::config::resolve_git_toplevel_path(&deleted_nested).is_none(),
            "H32-01: Missing nested worktree must not traverse upward into parent .git!"
        );
        let parent_ck = crate::config::canonical_repo_key(&parent_s);
        let deleted_ck = crate::config::canonical_repo_key(&deleted_s);
        assert_ne!(
            deleted_ck, parent_ck,
            "H32-01: Deleted nested worktree canonical key must NOT collide with live parent repo!"
        );

        // 2) Index the live parent repo in Watchdog and send a message targeting the deleted nested
        //    worktree -> Watchdog MUST refuse dispatch (0 spawns in parent!) and keep msg unpromoted!
        let db = Db::open(&base.join("h32_01.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _rx) = broadcast::channel::<String>(16);
        let _ = worker::create_work_order(
            &db,
            &cfg,
            DispatchWorkOrderReq {
                title: "Parent live WO".into(),
                spec: "s".into(),
                repo_path: parent_s.clone(),
                files_hint: vec![],
                verify_cmd: None,
                use_worktree: Some(false),
                requested_by: "claude".into(),
                max_steps: None,
                escalate_to: None,
                target_engine: Some("local".into()),
            },
        )
        .unwrap();
        let ten_mins_ago = (Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
        db.insert_agent_message(&AgentMessage {
            id: "msg_h32_deleted_wt".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: deleted_s.clone(),
            subject: "Edit deleted nested worktree".into(),
            body: "Must NEVER run in ParentRepo".into(),
            thread_id: "thr_h32_01".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: ten_mins_ago,
        })
        .unwrap();

        run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
        assert!(
            db.list_spawned_sessions(10).unwrap().is_empty(),
            "H32-01: Watchdog MUST NOT redirect deleted nested worktree to live parent repository!"
        );
        assert!(
            !state().lock().unwrap().promoted_msg_ids.contains("msg_h32_deleted_wt"),
            "H32-01: Rejected deleted-worktree message must remain unpromoted!"
        );

        drop(db);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn m32_01_prelaunch_cli_failure_restores_watchdog_retry_eligibility() {
        let base = std::env::temp_dir().join(format!("eq_m32_01_{}", &Uuid::new_v4().simple().to_string()[..8]));
        let repo_dir = base.join("LaunchRepo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        let repo_s = repo_dir.to_string_lossy().to_string();
        // Existing non-launchable file triggers `cli_available == true`, then synchronous `cmd.spawn()` failure!
        let bad_bin = base.join("broken_codex.bin");
        std::fs::write(&bad_bin, b"#!/nonexistent_equinox_interpreter_m32_01\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&bad_bin).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&bad_bin, perms).unwrap();
        }

        let db = Db::open(&base.join("m32_01.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = bad_bin.to_string_lossy().to_string();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _rx) = broadcast::channel::<String>(16);
        let ten_mins_ago = (Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
        let _ = worker::create_work_order(
            &db,
            &cfg,
            DispatchWorkOrderReq {
                title: "Seed WO".into(),
                spec: "s".into(),
                repo_path: repo_s.clone(),
                files_hint: vec![],
                verify_cmd: None,
                use_worktree: Some(false),
                requested_by: "claude".into(),
                max_steps: None,
                escalate_to: None,
                target_engine: Some("local".into()),
            },
        )
        .unwrap();
        db.insert_agent_message(&AgentMessage {
            id: "msg_m32_01_retry".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: repo_s.clone(),
            subject: "Task hitting broken binary".into(),
            body: "Should preserve retry eligibility".into(),
            thread_id: "thr_m32_01".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: ten_mins_ago,
        })
        .unwrap();

        // 1) First patrol hits synchronous pre-launch spawn error -> session transitions to `failed`,
        //    0 active sessions remain, NO cooldown committed, and message stays unpromoted!
        run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
        assert!(
            db.list_active_spawned_sessions().unwrap().is_empty(),
            "M32-01: Pre-launch failure MUST release active session slot!"
        );
        let hist = db.list_spawned_sessions(10).unwrap();
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].status, "failed");
        // M33-01: Confirmed pre-launch failure MUST revoke delivery trust & clear delivered IDs
        // so a matching reply referencing that failed session acknowledges 0 undelivered messages!
        assert!(
            !hist[0].delivery_trusted,
            "M33-01: Failed pre-launch session MUST NOT retain delivery_trusted=true!"
        );
        assert!(
            hist[0].delivered_msg_ids.is_empty(),
            "M33-01: Failed pre-launch session MUST clear delivered_msg_ids!"
        );
        assert_eq!(
            db.ack_replied_peer_messages_for_thread("codex", "claude", &repo_s, Some(&hist[0].id))
                .unwrap(),
            0,
            "M33-01: Reply referencing failed pre-launch session MUST acknowledge 0 messages!"
        );
        let wake_key = ("codex".to_string(), crate::config::canonical_repo_key(&repo_s));
        {
            let g = state().lock().unwrap();
            assert!(
                !g.promoted_msg_ids.contains("msg_m32_01_retry"),
                "M32-01: Pre-launch failure MUST NOT promote message ID!"
            );
            assert!(
                !g.last_wake_by_key.contains_key(&wake_key),
                "M32-01: Pre-launch failure MUST NOT commit wake cooldown!"
            );
        }

        // 2) Next patrol with healthy queue fallback immediately delivers `msg_m32_01_retry`!
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
        let active = db.list_active_spawned_sessions().unwrap();
        assert_eq!(
            active.len(),
            1,
            "M32-01: Watchdog MUST retry and deliver cleanly immediately after pre-launch recovery!"
        );
        assert_eq!(active[0].delivered_msg_ids, vec!["msg_m32_01_retry".to_string()]);
        assert!(active[0].delivery_trusted);

        drop(db);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn m32_02_03_04_05_06_l32_03_cycle33_integrity_suite() {
        let base = std::env::temp_dir().join(format!("eq_c33_suite_{}", &Uuid::new_v4().simple().to_string()[..8]));
        let repo_a = base.join("CheckoutA");
        let repo_b = base.join("CheckoutB");
        let repo_atlas = base.join("UniqueAtlas");
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();
        std::fs::create_dir_all(&repo_atlas).unwrap();
        let repo_a_s = repo_a.to_string_lossy().to_string();
        let repo_b_s = repo_b.to_string_lossy().to_string();
        let repo_atlas_s = repo_atlas.to_string_lossy().to_string();

        // L32-03 + L33-03: Simulate a real Cycle 31 fresh DB containing BOTH `work_orders`
        // (with accidental `delivered_msg_ids`) AND `spawned_sessions` (WITHOUT `delivery_trusted`,
        // holding a pre-existing legacy row with forged `delivered_msg_ids`) -> `Db::open` heals both!
        let db_path = base.join("c33_migrated.db");
        let t_base = Utc::now() - chrono::Duration::minutes(20);
        {
            let raw = rusqlite::Connection::open(&db_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE work_orders (
                    id TEXT PRIMARY KEY,
                    title TEXT NOT NULL,
                    spec TEXT NOT NULL,
                    repo_path TEXT NOT NULL,
                    files_hint TEXT NOT NULL DEFAULT '[]',
                    verify_cmd TEXT,
                    use_worktree INTEGER NOT NULL DEFAULT 1,
                    worktree_path TEXT,
                    branch_name TEXT,
                    requested_by TEXT NOT NULL,
                    assigned_engine TEXT NOT NULL,
                    escalate_to TEXT,
                    status TEXT NOT NULL,
                    max_steps INTEGER NOT NULL DEFAULT 16,
                    steps_taken INTEGER NOT NULL DEFAULT 0,
                    local_tokens_in INTEGER NOT NULL DEFAULT 0,
                    local_tokens_out INTEGER NOT NULL DEFAULT 0,
                    frontier_tokens_saved INTEGER NOT NULL DEFAULT 0,
                    verify_passed INTEGER,
                    verify_output TEXT,
                    git_diff TEXT,
                    summary TEXT,
                    error TEXT,
                    created_at TEXT NOT NULL,
                    started_at TEXT,
                    finished_at TEXT,
                    delivered_msg_ids TEXT NOT NULL DEFAULT '[]'
                );
                CREATE TABLE spawned_sessions (
                    id TEXT PRIMARY KEY,
                    target_provider TEXT NOT NULL,
                    requested_by TEXT NOT NULL,
                    model TEXT,
                    repo_path TEXT NOT NULL,
                    project TEXT NOT NULL,
                    title TEXT NOT NULL,
                    prompt TEXT NOT NULL,
                    mode TEXT NOT NULL,
                    status TEXT NOT NULL,
                    external_session_id TEXT,
                    output_summary TEXT,
                    error TEXT,
                    created_at TEXT NOT NULL,
                    started_at TEXT,
                    finished_at TEXT,
                    delivered_msg_ids TEXT NOT NULL DEFAULT '[]'
                );",
            )
            .unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (
                    id, target_provider, requested_by, model, repo_path, project, title, prompt,
                    mode, status, external_session_id, output_summary, error,
                    created_at, started_at, finished_at, delivered_msg_ids
                 ) VALUES (
                    'ses_c31_upgraded', 'codex', 'claude', NULL, ?1, 'CheckoutA',
                    'Legacy C31 row', 'p', 'antigravity_queue', 'succeeded', NULL, NULL, NULL,
                    ?2, NULL, ?2, '[\"msg_checkout_b\"]'
                 )",
                rusqlite::params![repo_a_s, t_base.to_rfc3339()],
            )
            .unwrap();
        }
        let db = Db::open(&db_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&db_path).unwrap();
            let mut stmt = raw.prepare("PRAGMA table_info(work_orders)").unwrap();
            let wo_cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .filter_map(|x| x.ok())
                .collect();
            assert!(
                !wo_cols.iter().any(|c| c == "delivered_msg_ids"),
                "L32-03: Upgrade migration MUST drop historical `work_orders.delivered_msg_ids`!"
            );
            let mut stmt2 = raw.prepare("PRAGMA table_info(spawned_sessions)").unwrap();
            let ss_cols: Vec<String> = stmt2
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .filter_map(|x| x.ok())
                .collect();
            assert!(ss_cols.iter().any(|c| c == "delivered_msg_ids"));
            assert!(ss_cols.iter().any(|c| c == "delivery_trusted"));
        }
        // L33-03: Existing upgraded Cycle 31 row MUST default to `delivery_trusted = false`!
        let upgraded_c31 = db.get_spawned_session("ses_c31_upgraded").unwrap().unwrap();
        assert!(
            !upgraded_c31.delivery_trusted,
            "L33-03: Historical Cycle 31 spawned_sessions row MUST migrate with delivery_trusted=false!"
        );

        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _rx) = broadcast::channel::<String>(16);

        // M32-02 + L33-03: Both the real upgraded Cycle 31 row AND an untrusted row for Checkout A
        // carrying forged Checkout B msg ID MUST acknowledge 0 messages (immediate ack AND sweep)!
        db.insert_agent_message(&AgentMessage {
            id: "msg_checkout_b".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: repo_b_s.clone(),
            subject: "Checkout B secret task".into(),
            body: "Stay unread".into(),
            thread_id: "thr_b".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t_base.to_rfc3339(),
        })
        .unwrap();
        assert_eq!(
            db.ack_replied_peer_messages_for_thread("codex", "claude", &repo_a_s, Some("ses_c31_upgraded"))
                .unwrap(),
            0,
            "L33-03 / M32-02: Upgraded Cycle 31 session row MUST NOT ack forged Checkout B message!"
        );
        db.insert_spawned_session(&SpawnedSession {
            id: "ses_legacy_untrusted".into(),
            target_provider: "codex".into(),
            requested_by: "claude".into(),
            model: None,
            repo_path: repo_a_s.clone(),
            project: "CheckoutA".into(),
            title: "Legacy Cycle 31 session".into(),
            prompt: "p".into(),
            mode: "antigravity_queue".into(),
            status: "succeeded".into(),
            external_session_id: None,
            output_summary: None,
            error: None,
            created_at: t_base.to_rfc3339(),
            started_at: None,
            finished_at: Some(t_base.to_rfc3339()),
            delivered_msg_ids: vec!["msg_checkout_b".into()],
            delivery_trusted: false,
        })
        .unwrap();
        assert_eq!(
            db.ack_replied_peer_messages_for_thread("codex", "claude", &repo_a_s, Some("ses_legacy_untrusted"))
                .unwrap(),
            0,
            "M32-02: Legacy untrusted delivery_trusted=0 session MUST NOT ack forged Checkout B message!"
        );
        db.insert_agent_message(&AgentMessage {
            id: "msg_legacy_reply".into(),
            from_provider: "codex".into(),
            to_provider: "claude".into(),
            project: repo_a_s.clone(),
            subject: "Reply on legacy session".into(),
            body: "done".into(),
            thread_id: "ses_legacy_untrusted".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: (t_base + chrono::Duration::minutes(2)).to_rfc3339(),
        })
        .unwrap();
        let _ = sweep_replied_peer_messages(&db);
        assert!(
            db.list_agent_messages(Some("codex"), true, 10)
                .unwrap()
                .iter()
                .any(|m| m.id == "msg_checkout_b"),
            "M32-02: Sweep MUST preserve Checkout B message when legacy session is untrusted!"
        );

        // M32-02 (positive path) + M32-04 (dashboard requester):
        // Index `UniqueAtlas` and send a basename-addressed message FROM `dashboard` -> Watchdog
        // creates `delivery_trusted = true` session with `to_provider="dashboard"` (NOT `"all"`)!
        let _ = worker::create_work_order(
            &db,
            &cfg,
            DispatchWorkOrderReq {
                title: "Atlas WO".into(),
                spec: "s".into(),
                repo_path: repo_atlas_s.clone(),
                files_hint: vec![],
                verify_cmd: None,
                use_worktree: Some(false),
                requested_by: "dashboard".into(),
                max_steps: None,
                escalate_to: None,
                target_engine: Some("local".into()),
            },
        )
        .unwrap();
        db.insert_agent_message(&AgentMessage {
            id: "msg_dash_atlas".into(),
            from_provider: "dashboard".into(),
            to_provider: "codex".into(),
            project: "UniqueAtlas".into(),
            subject: "Dashboard basename task".into(),
            body: "Execute and reply".into(),
            thread_id: "thr_dash".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t_base.to_rfc3339(),
        })
        .unwrap();
        run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
        let dash_sessions: Vec<SpawnedSession> = db
            .list_active_spawned_sessions()
            .unwrap()
            .into_iter()
            .filter(|s| s.delivered_msg_ids.iter().any(|id| id == "msg_dash_atlas"))
            .collect();
        assert_eq!(dash_sessions.len(), 1);
        assert!(dash_sessions[0].delivery_trusted);
        assert!(
            dash_sessions[0].prompt.contains("to_provider=\"dashboard\""),
            "M32-04: Dashboard delivery prompt MUST instruct `to_provider=\"dashboard\"`, got: {}",
            dash_sessions[0].prompt
        );
        assert!(!dash_sessions[0].prompt.contains("to_provider=\"all\""));
        // Claim + dispatch `dash_sessions[0]` and supply `session_claim_token` on terminal report (H40-02)!
        let dash_tok_a = claim_queued_session(&db, &dash_sessions[0].id);
        let _ = ack_spawned_session(
            &db,
            &tx,
            &dash_sessions[0].id,
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: Some("conv_dash_atlas".into()),
                output_summary: None,
                error: None,
                claim_token: Some(dash_tok_a.clone()),
            },
        )
        .unwrap();
        // Following the prompt acknowledges the basename-addressed dashboard message cleanly!
        let _ = orchestrator::send_agent_message(
            &db,
            &tx,
            SendAgentMsgReq {
                from_provider: "codex".into(),
                to_provider: "dashboard".into(),
                project: Some(repo_atlas_s.clone()),
                subject: "Atlas done".into(),
                body: "Completed".into(),
                thread_id: Some(dash_sessions[0].id.clone()),
                kind: None,
                session_outcome: Some(crate::db::AgentMessageOutcome::Succeeded),
                session_claim_token: Some(dash_tok_a),
            },
        )
        .unwrap();
        assert!(
            !db.list_agent_messages(Some("codex"), true, 20)
                .unwrap()
                .iter()
                .any(|m| m.id == "msg_dash_atlas"),
            "M32-02 + M32-04: Trusted dashboard reply MUST acknowledge basename-addressed message!"
        );

        // M32-03: Typo'd `ses_*` thread ID MUST fail closed and preserve ALL 5 unread messages
        // (both immediate ack AND sweep)!
        let db03 = Db::open(&base.join("m32_03.db")).unwrap();
        for idx in 1..=5 {
            db03.insert_agent_message(&AgentMessage {
                id: format!("msg_typo_{idx}"),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: repo_a_s.clone(),
                subject: format!("Order {idx}"),
                body: "work".into(),
                thread_id: format!("thr_t_{idx}"),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: (t_base + chrono::Duration::seconds(idx as i64 * 10)).to_rfc3339(),
            })
            .unwrap();
        }
        assert_eq!(
            db03.ack_replied_peer_messages_for_thread("codex", "claude", &repo_a_s, Some("ses_typo999999"))
                .unwrap(),
            0,
            "M32-03: Unresolved `ses_*` thread ID MUST fail closed (0 acks)!"
        );
        db03.insert_agent_message(&AgentMessage {
            id: "msg_typo_reply".into(),
            from_provider: "codex".into(),
            to_provider: "claude".into(),
            project: repo_a_s.clone(),
            subject: "Done with typo thread".into(),
            body: "done".into(),
            thread_id: "ses_typo999999".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: Utc::now().to_rfc3339(),
        })
        .unwrap();
        let _ = sweep_replied_peer_messages(&db03);
        let still_unread_03: Vec<String> = db03
            .list_agent_messages(Some("codex"), true, 20)
            .unwrap()
            .into_iter()
            .filter(|m| m.id.starts_with("msg_typo_"))
            .map(|m| m.id)
            .collect();
        assert_eq!(
            still_unread_03.len(),
            5,
            "M32-03: Mistyped `ses_*` ID MUST preserve all 5 messages in immediate ack AND sweep!"
        );

        // M32-05: Exact 5-step delayed-ACK resurrection repro!
        let db05 = Db::open(&base.join("m32_05.db")).unwrap();
        let sess_a = spawn_provider_session(
            db05.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: repo_a_s.clone(),
                project: None,
                title: "Session A".into(),
                prompt: "Run A".into(),
                keep_listening: false,
                allow_parallel: false,
            },
        )
        .await
        .unwrap();
        // Competing session B blocked while A is active
        assert!(
            spawn_provider_session(
                db05.clone(),
                cfg.clone(),
                engine.clone(),
                tx.clone(),
                SpawnSessionReq {
                    target_provider: "codex".into(),
                    requested_by: "claude".into(),
                    model: None,
                    repo_path: repo_a_s.clone(),
                    project: None,
                    title: "Session B blocked".into(),
                    prompt: "Run B".into(),
                    keep_listening: false,
                    allow_parallel: false,
                },
            )
            .await
            .is_err()
        );
        // Mark A succeeded -> insert B -> delayed ACK trying to restore A to `dispatched_to_app` REJECTED!
        let tok_a = claim_queued_session(&db05, &sess_a.id);
        let a_done = ack_spawned_session(
            &db05,
            &tx,
            &sess_a.id,
            AckSpawnedSessionReq {
                status: "succeeded".into(),
                external_session_id: None,
                output_summary: Some("Done".into()),
                error: None,
                claim_token: Some(tok_a),
            },
        )
        .unwrap();
        assert_eq!(a_done.status, "succeeded");
        let sess_b = spawn_provider_session(
            db05.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: repo_a_s.clone(),
                project: None,
                title: "Session B".into(),
                prompt: "Run B".into(),
                keep_listening: false,
                allow_parallel: false,
            },
        )
        .await
        .unwrap();
        assert!(
            ack_spawned_session(
                &db05,
                &tx,
                &sess_a.id,
                AckSpawnedSessionReq {
                    status: "dispatched_to_app".into(),
                    external_session_id: None,
                    output_summary: None,
                    error: None,
                    claim_token: None,
                },
            )
            .is_err(),
            "M32-05: Delayed ACK MUST NOT resurrect terminal session A!"
        );
        // Also reject backward active transition (`running` -> `queued`) and bogus status
        let tok_b = claim_queued_session(&db05, &sess_b.id);
        let _ = ack_spawned_session(
            &db05,
            &tx,
            &sess_b.id,
            AckSpawnedSessionReq {
                status: "running".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                claim_token: Some(tok_b.clone()),
            },
        )
        .unwrap();
        assert!(
            ack_spawned_session(
                &db05,
                &tx,
                &sess_b.id,
                AckSpawnedSessionReq {
                    status: "queued".into(),
                    external_session_id: None,
                    output_summary: None,
                    error: None,
                    claim_token: Some(tok_b),
                },
            )
            .is_err(),
            "M32-05: Backward transition running -> queued MUST be rejected!"
        );
        let active05 = db05.list_active_spawned_sessions().unwrap();
        assert_eq!(active05.len(), 1);
        assert_eq!(active05[0].id, sess_b.id);

        // M32-06: 25 older Gemini tasks + 1 newer Codex task (+ dashboard noise) -> Codex is
        // guaranteed visible at the top of `build_urgent_inbox_entries` AND never starved even
        // when 25 newer Gemini tasks arrive later!
        let db06 = Db::open(&base.join("m32_06.db")).unwrap();
        for i in 1..=25 {
            db06.insert_agent_message(&AgentMessage {
                id: format!("msg_gem_old_{i:02}"),
                from_provider: "claude".into(),
                to_provider: "gemini".into(),
                project: repo_a_s.clone(),
                subject: format!("Older Gemini task {i}"),
                body: "work".into(),
                thread_id: format!("thr_g_{i}"),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: (t_base + chrono::Duration::seconds(i as i64 * 5)).to_rfc3339(),
            })
            .unwrap();
        }
        db06.insert_agent_message(&AgentMessage {
            id: "msg_codex_fresh".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: repo_a_s.clone(),
            subject: "Fresh Codex task".into(),
            body: "Must be visible".into(),
            thread_id: "thr_cf".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: (t_base + chrono::Duration::minutes(5)).to_rfc3339(),
        })
        .unwrap();
        db06.insert_agent_message(&AgentMessage {
            id: "msg_to_dashboard_noise".into(),
            from_provider: "codex".into(),
            to_provider: "dashboard".into(),
            project: repo_a_s.clone(),
            subject: "Reply to dashboard".into(),
            body: "Not a CLI whisper".into(),
            thread_id: "thr_dn".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: (t_base + chrono::Duration::minutes(6)).to_rfc3339(),
        })
        .unwrap();
        let urgent1 = build_urgent_inbox_entries(&db06);
        assert_eq!(
            urgent1.first().map(|e| e.id.as_str()),
            Some("msg_codex_fresh"),
            "M32-06: Newer Codex task MUST surface first ahead of 25 older Gemini tasks!"
        );
        assert!(
            !urgent1.iter().any(|e| e.to_provider == "dashboard"),
            "M32-06: Replies targeting `dashboard` must not pollute CLI urgent inbox!"
        );
        // Now flood 25 EVEN NEWER Gemini tasks after Codex -> Codex STILL visible via per-provider cap!
        for i in 1..=25 {
            db06.insert_agent_message(&AgentMessage {
                id: format!("msg_gem_new_{i:02}"),
                from_provider: "claude".into(),
                to_provider: "gemini".into(),
                project: repo_a_s.clone(),
                subject: format!("Newer Gemini task {i}"),
                body: "work".into(),
                thread_id: format!("thr_gn_{i}"),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: (t_base + chrono::Duration::minutes(7) + chrono::Duration::seconds(i as i64))
                    .to_rfc3339(),
            })
            .unwrap();
        }
        let urgent2 = build_urgent_inbox_entries(&db06);
        assert!(
            urgent2.iter().any(|e| e.id == "msg_codex_fresh"),
            "M32-06: Per-provider cap MUST prevent 25 newer Gemini tasks from starving Codex!"
        );
        assert_eq!(
            urgent2.iter().filter(|e| e.to_provider == "gemini").count(),
            URGENT_INBOX_PER_PROVIDER_CAP
        );

        drop(db);
        drop(db03);
        drop(db05);
        drop(db06);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn cycle34_h33_01_02_m33_02_06_l33_01_02_hardening_suite() {
        let base = std::env::temp_dir().join(format!("eq_c34_{}", &Uuid::new_v4().simple().to_string()[..8]));
        let parent_repo = base.join("ParentGit");
        init_mock_git_repo(&parent_repo);
        let parent_s = parent_repo.to_string_lossy().to_string();

        // H33-01: Multi-byte Unicode thread identifiers (`ação`, `🚀a`, `éé`) MUST NEVER panic
        // or poison the shared SQLite mutex in immediate ack OR sweep!
        let db_u = Db::open(&base.join("h33_01_unicode.db")).unwrap();
        let (tx, _rx) = broadcast::channel::<String>(16);
        let t_old = (Utc::now() - chrono::Duration::minutes(15)).to_rfc3339();
        for (idx, tid) in ["ação", "🚀a", "éé"].iter().enumerate() {
            let dir_i = base.join(format!("UnicodeRepo_{idx}"));
            std::fs::create_dir_all(&dir_i).unwrap();
            let dir_s = dir_i.to_string_lossy().to_string();
            db_u.insert_agent_message(&AgentMessage {
                id: format!("msg_uni_req_{idx}"),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: dir_s.clone(),
                subject: format!("Unicode req {idx}"),
                body: "work".into(),
                thread_id: (*tid).into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_old.clone(),
            })
            .unwrap();
            let _ = orchestrator::send_agent_message(
                &db_u,
                &tx,
                SendAgentMsgReq {
                    from_provider: "codex".into(),
                    to_provider: "claude".into(),
                    project: Some(dir_s.clone()),
                    subject: format!("Unicode reply {idx}"),
                    body: "done".into(),
                    thread_id: Some((*tid).into()),
                    kind: None,
                    session_outcome: None,
                    session_claim_token: None,
                },
            )
            .unwrap();
            assert_eq!(sweep_replied_peer_messages(&db_u), 0);
            assert!(
                !db_u
                    .list_agent_messages(Some("codex"), true, 20)
                    .unwrap()
                    .iter()
                    .any(|m| m.id == format!("msg_uni_req_{idx}")),
                "H33-01: Unicode thread_id `{tid}` must NOT panic and must ack ordinary peer thread cleanly!"
            );
        }

        // H33-02 (a): Half-deleted nested worktree inside `.claude/worktrees/wt_half` (dir still
        // exists, its `.git` file was just removed mid-delete!) MUST NOT walk upward into `ParentGit`!
        let wt_half = parent_repo.join(".claude").join("worktrees").join("wt_half");
        std::fs::create_dir_all(&wt_half).unwrap();
        let wt_half_s = wt_half.to_string_lossy().to_string();
        assert!(
            crate::config::resolve_git_toplevel_path(&wt_half).is_none(),
            "H33-02: Half-deleted worktree inside `.claude/worktrees` must NOT walk into parent `.git`!"
        );
        assert_ne!(
            crate::config::canonical_repo_key(&wt_half_s),
            crate::config::canonical_repo_key(&parent_s)
        );

        // H33-02 (b): Concurrent deletion of an arbitrary nested worktree (outside `.claude/worktrees`)
        // AFTER Watchdog enters `PatrolReservePause` MUST abort dispatch (0 spawns in parent, unpromoted)!
        let wt_live = parent_repo.join("nested_ephemeral_wt");
        init_mock_linked_worktree(&parent_repo, &wt_live, "nested_ephemeral_wt");
        let wt_live_s = wt_live.to_string_lossy().to_string();
        let db_h2 = Db::open(&base.join("h33_02.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        for rp in [&parent_s, &wt_live_s] {
            let _ = worker::create_work_order(
                &db_h2,
                &cfg,
                DispatchWorkOrderReq {
                    title: "Index WO".into(),
                    spec: "s".into(),
                    repo_path: rp.clone(),
                    files_hint: vec![],
                    verify_cmd: None,
                    use_worktree: Some(false),
                    requested_by: "claude".into(),
                    max_steps: None,
                    escalate_to: None,
                    target_engine: Some("local".into()),
                },
            )
            .unwrap();
        }
        db_h2
            .insert_agent_message(&AgentMessage {
                id: "msg_h33_02_concurrent".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: wt_live_s.clone(),
                subject: "Edit ephemeral nested worktree".into(),
                body: "Must abort if wt_live loses .git or disappears".into(),
                thread_id: "thr_h33_02".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_old.clone(),
            })
            .unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let pause = PatrolReservePause {
            entered: entered.clone(),
            release: release.clone(),
        };
        let db_w = db_h2.clone();
        let cfg_w = cfg.clone();
        let eng_w = engine.clone();
        let tx_w = tx.clone();
        let tw = tokio::spawn(async move {
            run_watchdog_patrol_with_pause(&db_w, &cfg_w, &eng_w, &tx_w, Some(pause)).await;
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("H33-02: Watchdog must enter reservation pause");
        // Strip `.git` marker mid-dispatch (leaving empty directory!) — identity shifts from wt_live -> ParentGit!
        std::fs::remove_file(wt_live.join(".git")).unwrap();
        release.notify_one();
        tw.await.unwrap();
        assert!(
            db_h2.list_spawned_sessions(10).unwrap().is_empty(),
            "H33-02: Watchdog MUST abort when nested worktree loses `.git` mid-dispatch!"
        );
        assert!(
            !state().lock().unwrap().promoted_msg_ids.contains("msg_h33_02_concurrent"),
            "H33-02: Aborted concurrent-deletion message MUST stay unpromoted!"
        );

        // M33-02 + CL-L33-02: External relay ACK MUST reject daemon-managed `cli_autonomous` AND
        // `local_worker` sessions with typed `ExternallyUnmanaged` while preserving active reservation!
        let db_m2 = Db::open(&base.join("m33_02.db")).unwrap();
        let now_s = Utc::now().to_rfc3339();
        for (sid, mode) in [("ses_cli_owned", "cli_autonomous"), ("ses_loc_owned", "local_worker")] {
            db_m2
                .insert_spawned_session(&SpawnedSession {
                    id: sid.into(),
                    target_provider: if mode == "local_worker" { "local".into() } else { "codex".into() },
                    requested_by: "claude".into(),
                    model: None,
                    repo_path: parent_s.clone(),
                    project: "ParentGit".into(),
                    title: "Owned".into(),
                    prompt: "p".into(),
                    mode: mode.into(),
                    status: "running".into(),
                    external_session_id: None,
                    output_summary: None,
                    error: None,
                    created_at: now_s.clone(),
                    started_at: Some(now_s.clone()),
                    finished_at: None,
                    delivered_msg_ids: Vec::new(),
                    delivery_trusted: false,
                })
                .unwrap();
            let err = ack_spawned_session(
                &db_m2,
                &tx,
                sid,
                AckSpawnedSessionReq {
                    status: "succeeded".into(),
                    external_session_id: None,
                    output_summary: Some("Spoofed".into()),
                    error: None,
                    claim_token: None,
                },
            )
            .expect_err("M33-02: External ACK must NEVER complete daemon-managed session!");
            assert_eq!(
                err,
                crate::db::SessionTransitionError::ExternallyUnmanaged {
                    id: sid.into(),
                    mode: mode.into(),
                }
            );
        }
        assert_eq!(
            db_m2.list_active_spawned_sessions().unwrap().len(),
            2,
            "M33-02: Rejected external ACKs must keep live daemon reservations intact!"
        );
        // InternalDaemon CAN transition daemon-managed sessions cleanly
        let done_cli = db_m2
            .transition_spawned_session_atomic(
                "ses_cli_owned",
                "succeeded",
                None,
                Some("Finished".into()),
                None,
                &Utc::now().to_rfc3339(),
                crate::db::SessionTransitionActor::InternalDaemon,
            )
            .unwrap();
        assert_eq!(done_cli.status, "succeeded");

        // M33-03: Relay-dispatched (`dispatched_to_app`) session completes cleanly on verified peer
        // reply (releasing the slot for subsequent spawns) AND stale abandoned `dispatched_to_app`
        // (>45m) + `queued` (>60m) sessions are recovered by watchdog!
        let db_m3 = Db::open(&base.join("m33_03.db")).unwrap();
        let relay_sess = spawn_provider_session(
            db_m3.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: parent_s.clone(),
                project: None,
                title: "Relay task 1".into(),
                prompt: "Do work".into(),
                keep_listening: false,
                allow_parallel: false,
            },
        )
        .await
        .unwrap();
        let relay_tok = claim_queued_session(&db_m3, &relay_sess.id);
        let _ = ack_spawned_session(
            &db_m3,
            &tx,
            &relay_sess.id,
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: Some("conv_ext_1".into()),
                output_summary: None,
                error: None,
                claim_token: Some(relay_tok.clone()),
            },
        )
        .unwrap();
        // M34-01: Progress, blocked, and untagged replies MUST keep `dispatched_to_app` active!
        for (subj, outcome) in [
            ("ACK: starting now", None),
            ("Progress: 20% complete", Some(crate::db::AgentMessageOutcome::Progress)),
            ("Blocked: missing credentials", Some(crate::db::AgentMessageOutcome::Blocked)),
        ] {
            let _ = orchestrator::send_agent_message(
                &db_m3,
                &tx,
                SendAgentMsgReq {
                    from_provider: "codex".into(),
                    to_provider: "claude".into(),
                    project: Some(parent_s.clone()),
                    subject: subj.into(),
                    body: "Still working".into(),
                    thread_id: Some(relay_sess.id.clone()),
                    kind: None,
                    session_outcome: outcome,
                    session_claim_token: Some(relay_tok.clone()),
                },
            )
            .unwrap();
            assert_eq!(
                db_m3.get_spawned_session(&relay_sess.id).unwrap().unwrap().status,
                "dispatched_to_app",
                "M34-01: Intermediate reply `{subj}` MUST NOT prematurely complete relay session!"
            );
        }
        // Only explicit terminal `session_outcome = Succeeded` with matching `session_claim_token` completes the relay session!
        let _ = orchestrator::send_agent_message(
            &db_m3,
            &tx,
            SendAgentMsgReq {
                from_provider: "codex".into(),
                to_provider: "claude".into(),
                project: Some(parent_s.clone()),
                subject: "Relay task 1 finished".into(),
                body: "All checks green".into(),
                thread_id: Some(relay_sess.id.clone()),
                kind: None,
                session_outcome: Some(crate::db::AgentMessageOutcome::Succeeded),
                session_claim_token: Some(relay_tok),
            },
        )
        .unwrap();
        assert_eq!(
            db_m3.get_spawned_session(&relay_sess.id).unwrap().unwrap().status,
            "succeeded",
            "M33-03: Verified peer reply MUST complete active `dispatched_to_app` relay session!"
        );
        assert!(
            db_m3.list_active_spawned_sessions().unwrap().is_empty(),
            "M33-03: Active slot MUST be released after verified reply completion!"
        );
        // Subsequent same-checkout spawn without `allow_parallel` now succeeds immediately!
        let relay_sess_2 = spawn_provider_session(
            db_m3.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: parent_s.clone(),
                project: None,
                title: "Relay task 2".into(),
                prompt: "Follow-up".into(),
                keep_listening: false,
                allow_parallel: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(relay_sess_2.status, "queued");
        // Seed stale abandoned `dispatched_to_app` (50m ago) and `queued` (70m ago) -> watchdog fails both!
        let fifty_m_ago = (Utc::now() - chrono::Duration::minutes(50)).to_rfc3339();
        let seventy_m_ago = (Utc::now() - chrono::Duration::minutes(70)).to_rfc3339();
        db_m3
            .insert_spawned_session(&SpawnedSession {
                id: "ses_stale_dispatched".into(),
                target_provider: "gemini".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: parent_s.clone(),
                project: "ParentGit".into(),
                title: "Abandoned dispatch".into(),
                prompt: "p".into(),
                mode: "antigravity_queue".into(),
                status: "dispatched_to_app".into(),
                external_session_id: Some("conv_old".into()),
                output_summary: None,
                error: None,
                created_at: fifty_m_ago.clone(),
                started_at: Some(fifty_m_ago),
                finished_at: None,
                delivered_msg_ids: Vec::new(),
                delivery_trusted: false,
            })
            .unwrap();
        db_m3
            .insert_spawned_session(&SpawnedSession {
                id: "ses_stale_queued".into(),
                target_provider: "claude".into(),
                requested_by: "codex".into(),
                model: None,
                repo_path: parent_s.clone(),
                project: "ParentGit".into(),
                title: "Abandoned queue".into(),
                prompt: "p".into(),
                mode: "antigravity_queue".into(),
                status: "queued".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                created_at: seventy_m_ago,
                started_at: None,
                finished_at: None,
                delivered_msg_ids: Vec::new(),
                delivery_trusted: false,
            })
            .unwrap();
        run_watchdog_patrol_once(&db_m3, &cfg, &engine, &tx).await;
        assert_eq!(
            db_m3.get_spawned_session("ses_stale_dispatched").unwrap().unwrap().status,
            "failed",
            "M33-03: Abandoned `dispatched_to_app` (>45m) MUST time out to `failed`!"
        );
        assert_eq!(
            db_m3.get_spawned_session("ses_stale_queued").unwrap().unwrap().status,
            "failed",
            "M33-03: Abandoned `queued` (>60m) MUST time out to `failed`!"
        );

        // M33-04: Strict autonomous CLI failure classification (Claude `is_error=true`, nonzero
        // exits with partial output across Claude/Codex/Gemini, Codex stream error, stdin failure)!
        let claude_is_err = providers::classify_autonomous_cli_outcome(
            "claude",
            true,
            Some(0),
            r#"{"is_error":true,"result":"Rate limit exceeded"}"#,
            "",
            None,
            "",
            None,
        );
        assert!(claude_is_err.is_err(), "M33-04: Claude is_error=true MUST return Err!");
        assert!(
            providers::classify_autonomous_cli_outcome(
                "claude",
                false,
                Some(1),
                "partial stdout before crash",
                "fatal boom",
                None,
                "",
                None,
            )
            .is_err(),
            "M33-04: Claude nonzero exit with stdout MUST return Err!"
        );
        let codex_partial_err = providers::classify_autonomous_cli_outcome(
            "codex",
            false,
            Some(1),
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"Half-done"}}"#,
            "sandbox crash",
            None,
            "gpt-6.3-astra",
            None,
        )
        .expect_err("M33-04: Codex nonzero exit with partial agent output MUST return Err!");
        assert!(
            codex_partial_err.to_string().contains("Half-done"),
            "M33-04: Codex failure diagnostic should preserve partial output excerpt!"
        );
        assert!(
            providers::classify_autonomous_cli_outcome(
                "gemini",
                false,
                Some(2),
                "partial gemini text",
                "auth expired",
                None,
                "",
                None,
            )
            .is_err(),
            "M33-04: Gemini nonzero exit with stdout MUST return Err!"
        );
        assert!(
            providers::classify_autonomous_cli_outcome(
                "gemini",
                true,
                Some(0),
                "ignored prompt",
                "",
                None,
                "",
                Some("broken pipe"),
            )
            .is_err(),
            "M33-04: Stdin delivery error MUST return Err even when process exits 0!"
        );

        // M33-05: Relative existing directory (`"src"`) MUST be rejected consistently!
        assert!(
            spawn_provider_session(
                db_m3.clone(),
                cfg.clone(),
                engine.clone(),
                tx.clone(),
                SpawnSessionReq {
                    target_provider: "codex".into(),
                    requested_by: "dashboard".into(),
                    model: None,
                    repo_path: "src".into(),
                    project: None,
                    title: "Relative path test".into(),
                    prompt: "Should reject relative checkout".into(),
                    keep_listening: false,
                    allow_parallel: false,
                },
            )
            .await
            .is_err(),
            "M33-05: Relative checkout path `src` MUST be rejected!"
        );
        assert!(
            providers::launch_autonomous_provider_process(&cfg, "codex", None, "src", "edit").is_err(),
            "M33-05: Direct launcher MUST also reject relative checkout path `src`!"
        );

        // M33-06: `escalated` Work Order maps to `succeeded` with escalation metadata preserved!
        let escalated_wo = crate::db::WorkOrder {
            id: "wo_esc_1".into(),
            title: "Esc test".into(),
            spec: "s".into(),
            repo_path: parent_s.clone(),
            files_hint: vec![],
            verify_cmd: None,
            use_worktree: false,
            worktree_path: None,
            branch_name: None,
            requested_by: "codex".into(),
            assigned_engine: "local".into(),
            escalate_to: Some("claude".into()),
            status: "escalated".into(),
            max_steps: 6,
            steps_taken: 4,
            local_tokens_in: 100,
            local_tokens_out: 50,
            frontier_tokens_saved: 0,
            verify_passed: Some(true),
            verify_output: None,
            git_diff: None,
            summary: Some("Aplicado pelo Claude com sucesso".into()),
            error: None,
            local_model: String::new(),
            local_model_label: None,
            task_category: "coding".into(),
            duration_ms: 1200,
            diff_lines_added: 10,
            diff_lines_removed: 2,
            tool_errors: 0,
            quality_score: 90,
            audit_report: None,
            verified_patch_sha256: None,
            failure_category: None,
            created_at: now_s.clone(),
            started_at: Some(now_s.clone()),
            finished_at: Some(now_s.clone()),
        };
        let (st, sum, err) = map_local_work_order_outcome(&escalated_wo);
        assert_eq!(st, "succeeded", "M33-06: Escalated work order MUST map to succeeded!");
        assert!(sum.unwrap_or_default().contains("claude"));
        assert!(err.is_none());

        // L33-01 + L34-01: Non-vacuous small-DB sweep-ONLY synthetic failure test!
        // Seeds a REAL matching trusted session (`ses_sw_real`, `delivery_trusted=true`,
        // `delivered_msg_ids=["msg_sw_delivered"]`) so removing the synthetic-subject filter WOULD
        // fail this test; then verifies a positive-control normal reply DOES acknowledge `msg_sw_delivered`!
        let db_sw = Db::open(&base.join("l33_01_sweep.db")).unwrap();
        db_sw
            .insert_spawned_session(&SpawnedSession {
                id: "ses_sw_real".into(),
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: parent_s.clone(),
                project: "ParentGit".into(),
                title: "Trusted sweep session".into(),
                prompt: "p".into(),
                mode: "antigravity_queue".into(),
                status: "dispatched_to_app".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                created_at: t_old.clone(),
                started_at: Some(t_old.clone()),
                finished_at: None,
                delivered_msg_ids: vec!["msg_sw_delivered".into()],
                delivery_trusted: true,
            })
            .unwrap();
        db_sw
            .insert_agent_message(&AgentMessage {
                id: "msg_sw_delivered".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: parent_s.clone(),
                subject: "Delivered task".into(),
                body: "work".into(),
                thread_id: "thr_sw_1".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_old.clone(),
            })
            .unwrap();
        db_sw
            .insert_agent_message(&AgentMessage {
                id: "msg_sw_other".into(),
                from_provider: "gemini".into(),
                to_provider: "codex".into(),
                project: parent_s.clone(),
                subject: "Other task".into(),
                body: "work".into(),
                thread_id: "thr_sw_2".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_old.clone(),
            })
            .unwrap();
        db_sw
            .insert_agent_message(&AgentMessage {
                id: "msg_sw_synth_fail".into(),
                from_provider: "codex".into(),
                to_provider: "claude".into(),
                project: parent_s.clone(),
                subject: "[Falha ses_sw_real] Falhou".into(),
                body: "boom".into(),
                thread_id: "ses_sw_real".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: Utc::now().to_rfc3339(),
            })
            .unwrap();
        assert_eq!(
            db_sw.list_agent_messages(None, false, 120).unwrap().len(),
            3,
            "L33-01: Both target messages MUST be inside sweep's 120-row window!"
        );
        assert_eq!(
            sweep_replied_peer_messages(&db_sw),
            0,
            "L34-01: Synthetic `[Falha ses_sw_real]` MUST NOT ack delivered msg even with matching trusted session!"
        );
        let sw_unread: HashSet<String> = db_sw
            .list_agent_messages(Some("codex"), true, 20)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(sw_unread.contains("msg_sw_delivered"));
        assert!(sw_unread.contains("msg_sw_other"));
        // Positive control: a collector-verified non-synthetic reply on `ses_sw_real` DOES ack ONLY `msg_sw_delivered`!
        db_sw
            .insert_agent_message(&AgentMessage {
                id: "msg_sw_positive_reply".into(),
                from_provider: "codex".into(),
                to_provider: "claude".into(),
                project: parent_s.clone(),
                subject: "Real reply".into(),
                body: "Completed".into(),
                thread_id: "ses_sw_real".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: (Utc::now() + chrono::Duration::seconds(2)).to_rfc3339(),
            })
            .unwrap();
        {
            let raw_sw = rusqlite::Connection::open(&base.join("l33_01_sweep.db")).unwrap();
            raw_sw
                .execute(
                    "UPDATE agent_messages SET execution_verified = 1 WHERE id = 'msg_sw_positive_reply'",
                    [],
                )
                .unwrap();
        }
        assert_eq!(
            sweep_replied_peer_messages(&db_sw),
            1,
            "L34-01 positive control: Real reply referencing `ses_sw_real` MUST acknowledge `msg_sw_delivered`!"
        );
        let sw_after_pos: HashSet<String> = db_sw
            .list_agent_messages(Some("codex"), true, 20)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(!sw_after_pos.contains("msg_sw_delivered"));
        assert!(sw_after_pos.contains("msg_sw_other"));

        // L33-02: Broadcast burst (3+ newer `"all"` messages) MUST NOT hide direct Codex instruction!
        let mut entries: Vec<UrgentInboxEntry> = Vec::new();
        for i in 1..=3 {
            entries.push(UrgentInboxEntry {
                id: format!("msg_bcast_{i}"),
                from_provider: "claude".into(),
                to_provider: "all".into(),
                project: parent_s.clone(),
                subject: format!("Broadcast #{i}"),
                body_preview: "FYI".into(),
                created_at: Utc::now().to_rfc3339(),
            });
        }
        entries.push(UrgentInboxEntry {
            id: "msg_direct_codex".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: parent_s.clone(),
            subject: "Direct Codex mission".into(),
            body_preview: "Must not be buried by broadcasts".into(),
            created_at: t_old,
        });
        let hits = select_urgent_whisper_hits(&entries, "codex");
        assert_eq!(hits.len(), 3);
        assert!(
            hits.iter().any(|h| h.id == "msg_direct_codex"),
            "L33-02: Direct Codex instruction MUST survive 3 newer broadcasts!"
        );

        drop(db_u);
        drop(db_h2);
        drop(db_m2);
        drop(db_m3);
        drop(db_sw);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn cycle35_h34_01_m34_01_05_l34_02_hardening_suite() {
        let base = std::env::temp_dir().join(format!("eq_c35_{}", &Uuid::new_v4().simple().to_string()[..8]));
        let parent_repo = base.join("ParentEquinox");
        init_mock_git_repo(&parent_repo);
        let parent_s = parent_repo.to_string_lossy().to_string();

        // H34-01 (a): Equinox's own `.equinox-worktrees/<wo>` losing `.git` BEFORE initial message
        // resolution MUST fail `validate_checkout_git_integrity`, NEVER collapse into `ParentEquinox`,
        // AND NEVER dispatch as a non-Git directory!
        let eq_wt = parent_repo.join(".equinox-worktrees").join("wo_dead_marker");
        std::fs::create_dir_all(&eq_wt).unwrap(); // directory exists, `.git` missing!
        let eq_wt_s = eq_wt.to_string_lossy().to_string();
        assert!(crate::config::is_inside_worktree_container(&eq_wt));
        assert!(
            !crate::config::validate_checkout_git_integrity(&eq_wt),
            "H34-01: Invalidated `.equinox-worktrees` checkout without `.git` MUST fail integrity!"
        );
        assert!(crate::config::resolve_git_toplevel_path(&eq_wt).is_none());

        // H34-01 (b): Arbitrary separately-registered nested checkout (`ParentEquinox/custom_wt`)
        // that originally had its own `.git` and loses `.git` BEFORE patrol runs MUST NOT collapse
        // into `ParentEquinox`!
        let custom_wt = parent_repo.join("custom_nested_wt");
        init_mock_git_repo(&custom_wt);
        let custom_wt_s = custom_wt.to_string_lossy().to_string();
        // Legitimate non-registered subdir (`ParentEquinox/src`) still resolves cleanly to parent!
        let legit_src = parent_repo.join("src");
        std::fs::create_dir_all(&legit_src).unwrap();
        let legit_src_s = legit_src.to_string_lossy().to_string();

        let db = Db::open(&base.join("c35.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _rx) = broadcast::channel::<String>(16);
        let t_old = (Utc::now() - chrono::Duration::minutes(15)).to_rfc3339();

        for rp in [&parent_s, &eq_wt_s, &custom_wt_s] {
            let _ = worker::create_work_order(
                &db,
                &cfg,
                DispatchWorkOrderReq {
                    title: "Index WO".into(),
                    spec: "s".into(),
                    repo_path: rp.clone(),
                    files_hint: vec![],
                    verify_cmd: None,
                    use_worktree: Some(false),
                    requested_by: "claude".into(),
                    max_steps: None,
                    escalate_to: None,
                    target_engine: Some("local".into()),
                },
            )
            .unwrap();
        }
        // Now strip `custom_nested_wt/.git` BEFORE patrol runs!
        std::fs::remove_dir_all(custom_wt.join(".git")).unwrap();
        // Send messages targeting BOTH invalidated worktrees -> 0 spawns in ParentEquinox!
        for (mid, proj) in [("msg_h34_eqwt", &eq_wt_s), ("msg_h34_custom", &custom_wt_s)] {
            db.insert_agent_message(&AgentMessage {
                id: mid.into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: proj.clone(),
                subject: "Edit invalidated nested worktree".into(),
                body: "Must NEVER collapse into ParentEquinox".into(),
                thread_id: format!("thr_{mid}"),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_old.clone(),
            })
            .unwrap();
        }
        run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
        assert!(
            db.list_spawned_sessions(10).unwrap().is_empty(),
            "H34-01: Neither `.equinox-worktrees` nor separately registered `custom_nested_wt` losing `.git` before resolution may redirect to ParentEquinox!"
        );
        // Verify direct spawner and launcher also reject invalidated `.equinox-worktrees`
        assert!(
            spawn_provider_session(
                db.clone(),
                cfg.clone(),
                engine.clone(),
                tx.clone(),
                SpawnSessionReq {
                    target_provider: "codex".into(),
                    requested_by: "claude".into(),
                    model: None,
                    repo_path: eq_wt_s.clone(),
                    project: None,
                    title: "Invalidated wt".into(),
                    prompt: "Edit".into(),
                    keep_listening: false,
                    allow_parallel: false,
                },
            )
            .await
            .is_err()
        );
        // Positive check: legitimate subdir `ParentEquinox/src` still resolves cleanly while
        // historically independent `custom_nested_wt` (loaded from durable `known_checkouts`) stays blocked!
        let mut idx = WatchdogRepoIndex::default();
        for rec in db.list_known_checkouts().unwrap() {
            idx.index_known_checkout(&rec);
        }
        idx.index_repo(None, &parent_s);
        idx.index_repo(None, &custom_wt_s);
        assert!(idx.resolve(&custom_wt_s).is_none());
        assert_eq!(idx.resolve(&legit_src_s).map(|(_, rp)| rp), Some(parent_s.clone()));

        // M34-02: Transactional timeout eligibility & state-specific `state_updated_at`:
        // (a) 75m-old `queued` session ACKed to `dispatched_to_app` at `now` MUST NOT expire!
        let db2 = Db::open(&base.join("m34_02_03.db")).unwrap();
        let now_utc = Utc::now();
        let seventy_five_m_ago = (now_utc - chrono::Duration::minutes(75)).to_rfc3339();
        let thirty_m_ago = (now_utc - chrono::Duration::minutes(30)).to_rfc3339();
        db2.insert_spawned_session(&SpawnedSession {
            id: "ses_fresh_dispatch".into(),
            target_provider: "gemini".into(),
            requested_by: "claude".into(),
            model: None,
            repo_path: parent_s.clone(),
            project: "ParentEquinox".into(),
            title: "Was queued 75m".into(),
            prompt: "p".into(),
            mode: "antigravity_queue".into(),
            status: "queued".into(),
            external_session_id: None,
            output_summary: None,
            error: None,
            created_at: seventy_five_m_ago.clone(),
            started_at: None,
            finished_at: None,
            delivered_msg_ids: vec![],
            delivery_trusted: false,
        })
        .unwrap();
        // Relay claims & dispatches it RIGHT BEFORE timeout runs!
        let tok_fresh = claim_queued_session(&db2, "ses_fresh_dispatch");
        let _ = ack_spawned_session(
            &db2,
            &tx,
            "ses_fresh_dispatch",
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: Some("conv_fresh".into()),
                output_summary: None,
                error: None,
                claim_token: Some(tok_fresh),
            },
        )
        .unwrap();
        assert!(
            db2.expire_stale_spawned_session_atomic("ses_fresh_dispatch", Utc::now())
                .unwrap()
                .is_none(),
            "M34-02: Freshly dispatched session (even if previously queued 75m) MUST NOT expire!"
        );
        assert_eq!(
            db2.get_spawned_session("ses_fresh_dispatch").unwrap().unwrap().status,
            "dispatched_to_app"
        );
        // (b) 30m-old `dispatched_to_app` transitioning to `running` gets a fresh 25m window!
        db2.insert_spawned_session(&SpawnedSession {
            id: "ses_disp_to_run".into(),
            target_provider: "claude".into(),
            requested_by: "codex".into(),
            model: None,
            repo_path: parent_s.clone(),
            project: "ParentEquinox".into(),
            title: "Dispatched 30m ago".into(),
            prompt: "p".into(),
            mode: "antigravity_queue".into(),
            status: "queued".into(),
            external_session_id: None,
            output_summary: None,
            error: None,
            created_at: thirty_m_ago.clone(),
            started_at: None,
            finished_at: None,
            delivered_msg_ids: vec![],
            delivery_trusted: false,
        })
        .unwrap();
        let tok_d2r = claim_queued_session(&db2, "ses_disp_to_run");
        let _ = ack_spawned_session(
            &db2,
            &tx,
            "ses_disp_to_run",
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                claim_token: Some(tok_d2r.clone()),
            },
        )
        .unwrap();
        {
            let raw = rusqlite::Connection::open(base.join("m34_02_03.db")).unwrap();
            raw.execute(
                "UPDATE spawned_sessions SET started_at = ?1, state_updated_at = ?1 WHERE id = 'ses_disp_to_run'",
                rusqlite::params![thirty_m_ago],
            )
            .unwrap();
        }
        let _ = ack_spawned_session(
            &db2,
            &tx,
            "ses_disp_to_run",
            AckSpawnedSessionReq {
                status: "running".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                claim_token: Some(tok_d2r),
            },
        )
        .unwrap();
        assert!(
            db2.expire_stale_spawned_session_atomic("ses_disp_to_run", Utc::now())
                .unwrap()
                .is_none(),
            "M34-02: `dispatched_to_app -> running` after 30m MUST refresh `state_updated_at` and NOT time out!"
        );

        // M34-03: Uncollected `queued` watchdog session expiring after 75m MUST revoke
        // `delivery_trusted=0`, clear `delivered_msg_ids=[]`, block late ack, AND restore
        // `promoted_msg_ids` + `last_wake_by_key` so the next patrol cleanly retries!
        let db3 = Db::open(&base.join("m34_03.db")).unwrap();
        let retry_repo = base.join("RetryQueueRepo");
        std::fs::create_dir_all(&retry_repo).unwrap();
        let retry_s = retry_repo.to_string_lossy().to_string();
        let _ = worker::create_work_order(
            &db3,
            &cfg,
            DispatchWorkOrderReq {
                title: "Retry WO".into(),
                spec: "s".into(),
                repo_path: retry_s.clone(),
                files_hint: vec![],
                verify_cmd: None,
                use_worktree: Some(false),
                requested_by: "claude".into(),
                max_steps: None,
                escalate_to: None,
                target_engine: Some("local".into()),
            },
        )
        .unwrap();
        db3.insert_agent_message(&AgentMessage {
            id: "msg_uncollected_retry".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: retry_s.clone(),
            subject: "Needs retry after uncollected expiry".into(),
            body: "Execute".into(),
            thread_id: "thr_m34_03".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t_old.clone(),
        })
        .unwrap();
        db3.insert_spawned_session(&SpawnedSession {
            id: "ses_uncollected_75m".into(),
            target_provider: "codex".into(),
            requested_by: "claude".into(),
            model: None,
            repo_path: retry_s.clone(),
            project: "RetryQueueRepo".into(),
            title: "[Auto-Wake] uncollected".into(),
            prompt: "p".into(),
            mode: "antigravity_queue".into(),
            status: "queued".into(),
            external_session_id: None,
            output_summary: None,
            error: None,
            created_at: seventy_five_m_ago,
            started_at: None,
            finished_at: None,
            delivered_msg_ids: vec!["msg_uncollected_retry".into()],
            delivery_trusted: true,
        })
        .unwrap();
        {
            let mut g = state().lock().unwrap();
            g.promoted_msg_ids.insert("msg_uncollected_retry".into());
            g.last_wake_by_key.insert(
                ("codex".into(), crate::config::canonical_repo_key(&retry_s)),
                Instant::now(),
            );
        }
        // Single patrol expires `ses_uncollected_75m`, revokes trust & IDs, restores retry state,
        // AND re-dispatches `msg_uncollected_retry` cleanly in a brand-new session!
        run_watchdog_patrol_once(&db3, &cfg, &engine, &tx).await;
        let expired_row = db3.get_spawned_session("ses_uncollected_75m").unwrap().unwrap();
        assert_eq!(expired_row.status, "failed");
        assert!(
            !expired_row.delivery_trusted && expired_row.delivered_msg_ids.is_empty(),
            "M34-03: Expired uncollected `queued` session MUST revoke delivery_trusted and clear delivered_msg_ids!"
        );
        assert_eq!(
            db3.ack_replied_peer_messages_for_thread("codex", "claude", &retry_s, Some("ses_uncollected_75m"))
                .unwrap(),
            0,
            "M34-03: Reply citing timed-out uncollected session MUST acknowledge 0 messages!"
        );
        let retried_active = db3.list_active_spawned_sessions().unwrap();
        assert_eq!(
            retried_active.len(),
            1,
            "M34-03: Restored eligibility MUST allow clean re-dispatch of `msg_uncollected_retry`!"
        );
        assert_ne!(retried_active[0].id, "ses_uncollected_75m");
        assert_eq!(
            retried_active[0].delivered_msg_ids,
            vec!["msg_uncollected_retry".to_string()]
        );

        // M34-04 + M34-01 (failed outcome): Exact canonical provider allowlist rejects spoofed
        // substring labels (`not-codex`, `openai-observer`), while genuine `codex` with
        // `session_outcome = Failed` transitions cleanly to `failed`!
        assert_eq!(crate::db::canonical_peer_provider("not-codex"), None);
        assert_eq!(crate::db::canonical_peer_provider("openai-observer"), None);
        assert_eq!(crate::db::canonical_peer_provider("fake-claude"), None);
        assert_eq!(crate::db::canonical_peer_provider("codex"), Some("codex"));
        assert_eq!(crate::db::canonical_peer_provider("antigravity"), Some("gemini"));
        let tok_retry = claim_queued_session(&db3, &retried_active[0].id);
        let _ = ack_spawned_session(
            &db3,
            &tx,
            &retried_active[0].id,
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: Some("conv_retry".into()),
                output_summary: None,
                error: None,
                claim_token: Some(tok_retry.clone()),
            },
        )
        .unwrap();
        for spoof in ["not-codex", "openai-observer"] {
            let _ = orchestrator::send_agent_message(
                &db3,
                &tx,
                SendAgentMsgReq {
                    from_provider: spoof.into(),
                    to_provider: "claude".into(),
                    project: Some(retry_s.clone()),
                    subject: "Spoofed completion".into(),
                    body: "Should be ignored".into(),
                    thread_id: Some(retried_active[0].id.clone()),
                    kind: None,
                    session_outcome: Some(crate::db::AgentMessageOutcome::Succeeded),
                    session_claim_token: Some(tok_retry.clone()),
                },
            )
            .unwrap();
            assert_eq!(
                db3.get_spawned_session(&retried_active[0].id).unwrap().unwrap().status,
                "dispatched_to_app",
                "M34-04: Spoofed substring sender `{spoof}` MUST NOT complete `codex` session!"
            );
        }
        // Genuine `codex` sending `session_outcome = Failed` + valid `session_claim_token` marks session `failed`!
        let _ = orchestrator::send_agent_message(
            &db3,
            &tx,
            SendAgentMsgReq {
                from_provider: "codex".into(),
                to_provider: "claude".into(),
                project: Some(retry_s.clone()),
                subject: "Build unrecoverable".into(),
                body: "Missing dependency".into(),
                thread_id: Some(retried_active[0].id.clone()),
                kind: None,
                session_outcome: Some(crate::db::AgentMessageOutcome::Failed),
                session_claim_token: Some(tok_retry),
            },
        )
        .unwrap();
        assert_eq!(
            db3.get_spawned_session(&retried_active[0].id).unwrap().unwrap().status,
            "failed",
            "M34-01: Explicit terminal `session_outcome=failed` MUST transition session to `failed`!"
        );

        // M34-05 + L34-02: Mixed Claude JSON output cannot conceal `is_error=true`, diagnostics
        // preserve exit/stderr/stream error, and zero-exit + nonzero-exit Codex stream errors fail!
        let mixed_claude = "{\"is_error\":true,\"result\":\"Rate limit exceeded\"}\n{\"session_id\":\"example\"}";
        let mixed_err = providers::classify_autonomous_cli_outcome(
            "claude",
            true,
            Some(0),
            mixed_claude,
            "http 429",
            None,
            "",
            None,
        )
        .expect_err("M34-05: Trailing metadata JSON line MUST NOT conceal Claude is_error=true!");
        let mixed_s = mixed_err.to_string();
        assert!(mixed_s.contains("Rate limit exceeded"));
        assert!(mixed_s.contains("exit=0") && mixed_s.contains("http 429"), "L34-02: Diagnostics missing: {mixed_s}");
        assert!(
            providers::parse_claude_json_output(r#"{"session_id":"only-meta"}"#, 100).is_err(),
            "M34-05: Metadata-only JSON without result envelope must NOT parse as empty success!"
        );
        let codex_zero_stream_err = providers::classify_autonomous_cli_outcome(
            "codex",
            true,
            Some(0),
            r#"{"type":"turn.failed","error":{"message":"context window exceeded"}}"#,
            "",
            None,
            "gpt-6.3-astra",
            None,
        )
        .expect_err("L34-02: Zero-exit Codex turn.failed stream event MUST return Err!");
        assert!(codex_zero_stream_err.to_string().contains("context window exceeded"));
        let codex_nonzero_stream_err = providers::classify_autonomous_cli_outcome(
            "codex",
            false,
            Some(1),
            r#"{"type":"error","message":"sandbox denied"}"#,
            "",
            None,
            "gpt-6.3-astra",
            None,
        )
        .expect_err("L34-02: Nonzero-exit Codex JSONL error with empty stderr MUST preserve stream error!");
        let nz_s = codex_nonzero_stream_err.to_string();
        assert!(nz_s.contains("sandbox denied") && nz_s.contains("exit=1"), "L34-02: {nz_s}");

        drop(db);
        drop(db2);
        drop(db3);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn cycle36_h35_01_m35_01_07_l35_01_02_hardening_suite() {
        let base = std::env::temp_dir().join(format!("eq_c36_{}", &Uuid::new_v4().simple().to_string()[..8]));
        let parent_p = base.join("ParentP");
        init_mock_git_repo(&parent_p);
        let parent_s = parent_p.to_string_lossy().to_string();

        // H35-01 + M35-06: Exercise ALL 8 checkout-boundary cases!
        let dead_eq_wt = parent_p.join(".equinox-worktrees").join("dead");
        let dead_team_wt = parent_p.join("team-worktrees").join("dead");
        let live_eq_wt = parent_p.join(".equinox-worktrees").join("live");
        let live_eq_wt_src = live_eq_wt.join("src");
        let custom_wt = parent_p.join("custom");
        let custom_wt_src = custom_wt.join("src");
        let parent_src = parent_p.join("src");
        let dead_shared = parent_p.join(".equinox-worktrees").join("SharedApp");
        let live_shared = base.join("OtherRoot").join("SharedApp");
        for d in [
            &dead_eq_wt,
            &dead_team_wt,
            &live_eq_wt_src,
            &custom_wt_src,
            &parent_src,
            &dead_shared,
            &live_shared,
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        init_mock_linked_worktree(&parent_p, &live_eq_wt, "live");
        init_mock_git_repo(&live_shared);
        // Record `custom_wt` while it is a real independent nested Git root, then strip its `.git`
        // (modeling the realistic H35-01/H36-01 lifecycle while keeping ordinary `/P/src` valid per M36-07!).
        init_mock_git_repo(&custom_wt);
        let custom_known = crate::db::KnownCheckoutRecord {
            raw_norm: crate::config::normalize_raw_dir_identity(&custom_wt.to_string_lossy()),
            repo_path: custom_wt.to_string_lossy().to_string(),
            display_name: None,
            had_own_git_root: true,
            checkout_canon_key: crate::config::canonical_repo_key(&custom_wt.to_string_lossy()),
            aliases: Vec::new(),
        };
        std::fs::remove_dir_all(custom_wt.join(".git")).unwrap();

        let dead_eq_s = dead_eq_wt.to_string_lossy().to_string();
        let dead_team_s = dead_team_wt.to_string_lossy().to_string();
        let live_eq_s = live_eq_wt.to_string_lossy().to_string();
        let live_eq_src_s = live_eq_wt_src.to_string_lossy().to_string();
        let custom_s = custom_wt.to_string_lossy().to_string();
        let custom_src_s = custom_wt_src.to_string_lossy().to_string();
        let parent_src_s = parent_src.to_string_lossy().to_string();
        let dead_shared_s = dead_shared.to_string_lossy().to_string();
        let live_shared_s = live_shared.to_string_lossy().to_string();

        // (a) With parent `/P`, historically independent `/P/custom` (now stripped), healthy
        //     `/P/.equinox-worktrees/live`, and colliding dead+live `SharedApp` indexed:
        let mut idx = WatchdogRepoIndex::default();
        idx.index_known_checkout(&custom_known);
        idx.index_repo(None, &parent_s);
        idx.index_repo(None, &custom_s);
        idx.index_repo(None, &live_eq_s);
        idx.index_repo(None, &dead_shared_s);
        idx.index_repo(None, &live_shared_s);
        assert!(idx.resolve(&dead_eq_s).is_none(), "H35-01: .equinox-worktrees/dead rejected");
        assert!(idx.resolve(&dead_team_s).is_none(), "H35-01: team-worktrees/dead rejected");
        assert!(idx.resolve(&custom_s).is_none(), "H35-01: invalidated /P/custom rejected");
        assert!(idx.resolve(&custom_src_s).is_none(), "H35-01: descendant /P/custom/src MUST be rejected!");
        assert!(idx.resolve("custom").is_none(), "H35-01: alias `custom` MUST be blocked!");
        assert!(
            idx.resolve("SharedApp").is_none(),
            "H35-01: Invalidated `.equinox-worktrees/SharedApp` MUST keep basename `SharedApp` ambiguous!"
        );
        assert_eq!(
            idx.resolve(&parent_src_s).map(|(_, rp)| rp),
            Some(parent_s.clone()),
            "H35-01: Ordinary `/P/src` still resolves to `/P`"
        );
        assert_eq!(
            idx.resolve(&live_eq_src_s).map(|(_, rp)| rp),
            Some(live_eq_s.clone()),
            "M35-06: Legitimate worktree subdir `.equinox-worktrees/live/src` MUST resolve to `.equinox-worktrees/live`!"
        );
        // Also verify reverse index order (live SharedApp first, then dead SharedApp) still blocks alias!
        let mut idx_rev = WatchdogRepoIndex::default();
        idx_rev.index_repo(None, &live_shared_s);
        idx_rev.index_repo(None, &dead_shared_s);
        assert!(idx_rev.resolve("SharedApp").is_none());
        // (b) Without parent `/P` indexed: historically independent `/P/custom` losing `.git` MUST NOT be accepted with `/P` identity!
        let mut idx_no_parent = WatchdogRepoIndex::default();
        idx_no_parent.index_known_checkout(&custom_known);
        idx_no_parent.index_repo(None, &custom_s);
        assert!(
            idx_no_parent.resolve(&custom_s).is_none(),
            "H35-01: Invalidated `/P/custom` without parent indexed MUST be rejected!"
        );
        assert!(idx_no_parent.resolve("custom").is_none());

        // M35-07 + L35-02: Queued dispatch revalidates checkout integrity at collection time,
        // atomically fails invalidated deliveries, revokes trust/IDs, AND retires `[Spawn]` notice!
        let db = Db::open(&base.join("c36.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _rx) = broadcast::channel::<String>(16);
        let queued_wt = parent_p.join(".equinox-worktrees").join("queued_live");
        init_mock_linked_worktree(&parent_p, &queued_wt, "queued_live");
        let queued_wt_s = queued_wt.to_string_lossy().to_string();
        let q_sess = spawn_provider_session(
            db.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: queued_wt_s.clone(),
                project: None,
                title: "Queued worktree mission".into(),
                prompt: "Run inside queued_live".into(),
                keep_listening: false,
                allow_parallel: false,
            },
        )
        .await
        .unwrap();
        // Verify unread `[Spawn {id}]` notification exists prior to invalidation
        assert!(
            db.list_agent_messages(Some("codex"), true, 10)
                .unwrap()
                .iter()
                .any(|m| m.thread_id == q_sess.id && m.subject.starts_with("[Spawn ")),
            "L35-02 setup: unread `[Spawn]` notice should exist before revocation"
        );
        // Strip `.git` marker BEFORE Relay collects dispatch queue!
        std::fs::remove_file(queued_wt.join(".git")).unwrap();
        let validated_queue = list_validated_queued_dispatches(&db, &tx, Some("codex"), 20);
        assert!(
            validated_queue.is_empty(),
            "M35-07: Collection-time revalidation MUST NOT return invalidated queued worktree dispatch!"
        );
        let failed_q = db.get_spawned_session(&q_sess.id).unwrap().unwrap();
        assert_eq!(failed_q.status, "failed");
        assert!(!failed_q.delivery_trusted && failed_q.delivered_msg_ids.is_empty());
        assert!(
            !db.list_agent_messages(Some("codex"), true, 10)
                .unwrap()
                .iter()
                .any(|m| m.thread_id == q_sess.id && m.subject.starts_with("[Spawn ")),
            "L35-02: Revocation MUST retire obsolete unread `[Spawn]` inbox notification!"
        );

        // M35-01: Test BOTH orderings — Failure BEFORE Promotion AND Promotion BEFORE Failure -> 0 promoted, 0 cooldown!
        let m35_01_dir = base.join("M3501Repo");
        std::fs::create_dir_all(&m35_01_dir).unwrap();
        let m35_01_s = m35_01_dir.to_string_lossy().to_string();
        let wake_k = ("codex".to_string(), crate::config::canonical_repo_key(&m35_01_s));
        let sess_race = SpawnedSession {
            id: "ses_race_fail_first".into(),
            target_provider: "codex".into(),
            requested_by: "claude".into(),
            model: None,
            repo_path: m35_01_s.clone(),
            project: "M3501Repo".into(),
            title: "[Auto-Wake] race".into(),
            prompt: "p".into(),
            mode: "antigravity_queue".into(),
            status: "queued".into(),
            external_session_id: None,
            output_summary: None,
            error: None,
            created_at: Utc::now().to_rfc3339(),
            started_at: None,
            finished_at: None,
            delivered_msg_ids: vec!["msg_race_fail_first".into()],
            delivery_trusted: true,
        };
        db.insert_spawned_session(&sess_race).unwrap();
        // Fast Relay failure arrives BEFORE watchdog commits promotion!
        let _ = ack_spawned_session(
            &db,
            &tx,
            &sess_race.id,
            AckSpawnedSessionReq {
                status: "failed".into(),
                external_session_id: None,
                output_summary: None,
                error: Some("Relay could not open tab".into()),
                claim_token: None,
            },
        )
        .unwrap();
        let mut guard1 = WakeReservationGuard::new(wake_k.clone());
        let committed = commit_watchdog_dispatch_promotion(
            &db,
            &sess_race,
            &wake_k,
            &["msg_race_fail_first".to_string()],
            "should skip".into(),
            &mut guard1,
        );
        assert!(!committed, "M35-01: Promotion arriving AFTER Relay failure MUST NOT commit!");
        {
            let g = state().lock().unwrap();
            assert!(!g.promoted_msg_ids.contains("msg_race_fail_first"));
            assert!(!g.last_wake_by_key.contains_key(&wake_k));
        }

        // M35-02: Cached acknowledgement authority MUST NOT survive revocation!
        let t_old = (Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
        db.insert_agent_message(&AgentMessage {
            id: "msg_m35_02".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: m35_01_s.clone(),
            subject: "Revocation race task".into(),
            body: "work".into(),
            thread_id: "thr_m35_02".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t_old.clone(),
        })
        .unwrap();
        let sess_rev = SpawnedSession {
            id: "ses_m35_02_rev".into(),
            target_provider: "codex".into(),
            requested_by: "claude".into(),
            model: None,
            repo_path: m35_01_s.clone(),
            project: "M3501Repo".into(),
            title: "[Auto-Wake] rev".into(),
            prompt: "p".into(),
            mode: "antigravity_queue".into(),
            status: "queued".into(),
            external_session_id: None,
            output_summary: None,
            error: None,
            created_at: t_old.clone(),
            started_at: None,
            finished_at: None,
            delivered_msg_ids: vec!["msg_m35_02".into()],
            delivery_trusted: true,
        };
        db.insert_spawned_session(&sess_rev).unwrap();
        let tok_rev = claim_queued_session(&db, &sess_rev.id);
        let _ = ack_spawned_session(
            &db,
            &tx,
            &sess_rev.id,
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                claim_token: Some(tok_rev.clone()),
            },
        )
        .unwrap();
        // Step 1: Classify while trusted (with valid collector claim_token)
        assert_eq!(
            db.classify_session_ack_scope_with_checkout(
                "codex",
                &m35_01_s,
                None,
                None,
                None,
                None,
                false,
                Some(&tok_rev),
                Some(&sess_rev.id),
            )
            .unwrap(),
            crate::db::SessionAckScope::DeliveredIds(vec!["msg_m35_02".into()])
        );
        // Step 2: Revoke via confirmed pre-opening failure ACK
        let _ = ack_spawned_session(
            &db,
            &tx,
            &sess_rev.id,
            AckSpawnedSessionReq {
                status: "failed".into(),
                external_session_id: None,
                output_summary: None,
                error: Some("failed before opening".into()),
                claim_token: Some(tok_rev),
            },
        )
        .unwrap();
        // Step 3: Attempt to apply previously cached authority -> MUST fail closed (false, still unread)!
        db.insert_agent_message(&AgentMessage {
            id: "rep_m35_02_cached".into(),
            from_provider: "codex".into(),
            to_provider: "claude".into(),
            project: m35_01_s.clone(),
            subject: "Cached reply".into(),
            body: "Done".into(),
            thread_id: sess_rev.id.clone(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: Utc::now().to_rfc3339(),
        })
        .unwrap();
        assert!(
            !db.ack_message_if_session_still_trusted_atomic(
                "msg_m35_02",
                &sess_rev.id,
                "rep_m35_02_cached",
                "codex",
                "claude",
                &m35_01_s,
                None,
                None,
                None,
                None,
                true,
            )
            .unwrap(),
            "M35-02: Cached acknowledgement MUST NOT mark message read after session revocation!"
        );
        assert!(
            db.list_agent_messages(Some("codex"), true, 20)
                .unwrap()
                .iter()
                .any(|m| m.id == "msg_m35_02")
        );

        // M35-03: Non-canonical `frontier` requester rejected; default `dashboard` succeeds & completes!
        assert!(
            spawn_provider_session(
                db.clone(),
                cfg.clone(),
                engine.clone(),
                tx.clone(),
                SpawnSessionReq {
                    target_provider: "codex".into(),
                    requested_by: "frontier".into(),
                    model: None,
                    repo_path: m35_01_s.clone(),
                    project: None,
                    title: "Legacy frontier requester".into(),
                    prompt: "Should reject non-canonical requester".into(),
                    keep_listening: false,
                    allow_parallel: false,
                },
            )
            .await
            .is_err(),
            "M35-03: Non-canonical requester `frontier` MUST be rejected!"
        );
        let dash_s = spawn_provider_session(
            db.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "codex".into(),
                requested_by: "dashboard".into(),
                model: None,
                repo_path: m35_01_s.clone(),
                project: None,
                title: "Default dashboard requester".into(),
                prompt: "Completable".into(),
                keep_listening: false,
                allow_parallel: false,
            },
        )
        .await
        .unwrap();
        assert!(dash_s.prompt.contains("to_provider=\"dashboard\""));
        let dash_tok = claim_queued_session(&db, &dash_s.id);
        let _ = ack_spawned_session(
            &db,
            &tx,
            &dash_s.id,
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: Some("conv_dash_m35".into()),
                output_summary: None,
                error: None,
                claim_token: Some(dash_tok.clone()),
            },
        )
        .unwrap();
        let _ = orchestrator::send_agent_message(
            &db,
            &tx,
            SendAgentMsgReq {
                from_provider: "codex".into(),
                to_provider: "dashboard".into(),
                project: Some(m35_01_s.clone()),
                subject: "Done".into(),
                body: "OK".into(),
                thread_id: Some(dash_s.id.clone()),
                kind: None,
                session_outcome: Some(crate::db::AgentMessageOutcome::Succeeded),
                session_claim_token: Some(dash_tok),
            },
        )
        .unwrap();
        assert_eq!(
            db.get_spawned_session(&dash_s.id).unwrap().unwrap().status,
            "succeeded",
            "M35-03: Default `dashboard` requester session MUST complete cleanly!"
        );

        // M35-04: Immediate project-fallback ack rejects spoofed labels (`not-codex`, `openai-observer`)
        // AND matches canonical aliases (`codex` <-> `openai`)!
        let db4 = Db::open(&base.join("m35_04.db")).unwrap();
        db4.insert_agent_message(&AgentMessage {
            id: "msg_bcast_claude".into(),
            from_provider: "claude".into(),
            to_provider: "all".into(),
            project: m35_01_s.clone(),
            subject: "Broadcast".into(),
            body: "FYI".into(),
            thread_id: "thr_bcast".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t_old.clone(),
        })
        .unwrap();
        assert_eq!(
            db4.ack_replied_peer_messages_for_thread("not-codex", "claude", &m35_01_s, None).unwrap(),
            0,
            "M35-04: Spoofed `not-codex` MUST NOT ack `claude -> all` broadcast!"
        );
        assert_eq!(
            db4.ack_replied_peer_messages_for_thread("openai-observer", "claude", &m35_01_s, None)
                .unwrap(),
            0,
            "M35-04: Spoofed `openai-observer` MUST NOT ack `claude -> all` broadcast!"
        );
        db4.insert_agent_message(&AgentMessage {
            id: "msg_to_openai_alias".into(),
            from_provider: "claude".into(),
            to_provider: "openai".into(),
            project: parent_s.clone(),
            subject: "Alias target".into(),
            body: "Work".into(),
            thread_id: "thr_alias".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t_old,
        })
        .unwrap();
        assert_eq!(
            db4.ack_replied_peer_messages_for_thread("codex", "claude", &parent_s, None).unwrap(),
            1,
            "M35-04: Canonical `codex` reply MUST acknowledge message stored with supported alias `openai`!"
        );

        // M35-05: ALL 6 Claude autonomous output classification cases!
        for (label, payload) in [
            ("metadata-only", r#"{"session_id":"only-meta"}"#),
            ("null-result", r#"{"type":"result","result":null}"#),
            (
                "pretty-printed-error-then-meta",
                "{\n  \"is_error\": true,\n  \"result\": \"Pretty rate limit\"\n}\n{\n  \"session_id\": \"s1\"\n}",
            ),
            (
                "error-array-then-ok-obj",
                "[{\"is_error\":true,\"result\":\"Array boom\"}]\n{\"type\":\"result\",\"result\":\"ok\"}",
            ),
        ] {
            assert!(
                providers::classify_autonomous_cli_outcome("claude", true, Some(0), payload, "", None, "", None)
                    .is_err(),
                "M35-05: Autonomous Claude classifier MUST reject `{label}`!"
            );
        }
        let valid_claude = providers::classify_autonomous_cli_outcome(
            "claude",
            true,
            Some(0),
            "{\"type\":\"result\",\"result\":\"Done\",\"session_id\":\"s_ok\"}\n{\"session_id\":\"s_ok\"}",
            "",
            None,
            "",
            None,
        )
        .unwrap();
        assert_eq!(valid_claude, ("Done".to_string(), Some("s_ok".to_string())));

        // L35-01: Strict 4-value MCP outcome parsing contract (NO undocumented aliases!)
        assert_eq!(crate::db::AgentMessageOutcome::parse("progress"), Some(crate::db::AgentMessageOutcome::Progress));
        assert_eq!(crate::db::AgentMessageOutcome::parse("blocked"), Some(crate::db::AgentMessageOutcome::Blocked));
        assert_eq!(crate::db::AgentMessageOutcome::parse("succeeded"), Some(crate::db::AgentMessageOutcome::Succeeded));
        assert_eq!(crate::db::AgentMessageOutcome::parse("failed"), Some(crate::db::AgentMessageOutcome::Failed));
        assert_eq!(crate::db::AgentMessageOutcome::parse("completed"), None);
        assert_eq!(crate::db::AgentMessageOutcome::parse("done"), None);
        assert_eq!(crate::db::AgentMessageOutcome::parse("error"), None);

        drop(db);
        drop(db4);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn cycle37_h36_01_02_m36_01_07_l36_01_02_hardening_suite() {
        let base = std::env::temp_dir().join(format!("eq_c37_{}", &Uuid::new_v4().simple().to_string()[..8]));
        let parent_p = base.join("ParentP");
        let parent_src = parent_p.join("src");
        let custom_wt = parent_p.join("custom");
        let custom_src = custom_wt.join("src");
        let live_wt = parent_p.join(".equinox-worktrees").join("live");
        let live_wt_src = live_wt.join("src");
        let dead_shared = parent_p.join(".equinox-worktrees").join("SharedApp");
        let live_shared = base.join("OtherRoot").join("SharedApp");
        let top_repo = base.join("TopLevelRepo");
        let dangling_wt = parent_p.join(".equinox-worktrees").join("dangling");
        for d in [
            &parent_src,
            &custom_src,
            &live_wt_src,
            &dead_shared,
            &live_shared,
            &top_repo,
            &dangling_wt,
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        init_mock_git_repo(&parent_p);
        init_mock_linked_worktree(&parent_p, &live_wt, "live");
        init_mock_linked_worktree(&parent_p, &dead_shared, "SharedApp");
        init_mock_git_repo(&custom_wt);
        init_mock_git_repo(&live_shared);
        init_mock_git_repo(&top_repo);
        std::fs::write(dangling_wt.join(".git"), "gitdir: ../../.git/worktrees/does_not_exist\n").unwrap();

        let parent_s = parent_p.to_string_lossy().to_string();
        let parent_src_s = parent_src.to_string_lossy().to_string();
        let custom_s = custom_wt.to_string_lossy().to_string();
        let custom_src_s = custom_src.to_string_lossy().to_string();
        let live_wt_s = live_wt.to_string_lossy().to_string();
        let live_wt_src_s = live_wt_src.to_string_lossy().to_string();
        let dead_shared_s = dead_shared.to_string_lossy().to_string();
        let live_shared_s = live_shared.to_string_lossy().to_string();
        let top_repo_s = top_repo.to_string_lossy().to_string();
        let dangling_wt_s = dangling_wt.to_string_lossy().to_string();

        // M36-02: Linked worktree `.git` file with dangling `gitdir:` target MUST be rejected!
        assert!(crate::config::resolve_git_toplevel_path(&live_wt).is_some());
        assert!(crate::config::resolve_git_toplevel_path(&dangling_wt).is_none());
        assert!(!crate::config::validate_checkout_git_integrity(&dangling_wt));

        let db_path = base.join("c37.db");
        let db = Db::open(&db_path).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _rx) = broadcast::channel::<String>(32);

        // H36-01 + M36-07: Register `/P`, ordinary `/P/src`, healthy `live` + ordinary `live/src`,
        // AND register `/P/custom` & `dead_shared` ONLY via temporary leases + queued session.
        for rp in [&parent_s, &parent_src_s, &live_wt_s, &live_wt_src_s, &live_shared_s] {
            let _ = worker::create_work_order(
                &db,
                &cfg,
                DispatchWorkOrderReq {
                    title: "Index WO".into(),
                    spec: "s".into(),
                    repo_path: rp.clone(),
                    files_hint: vec![],
                    verify_cmd: None,
                    use_worktree: Some(false),
                    requested_by: "claude".into(),
                    max_steps: None,
                    escalate_to: None,
                    target_engine: Some("local".into()),
                },
            )
            .unwrap();
        }
        let now_s = Utc::now().to_rfc3339();
        let fut_s = (Utc::now() + chrono::Duration::minutes(20)).to_rfc3339();
        db.insert_file_lease(&crate::db::AgentFileLease {
            id: "lease_custom_c37".into(),
            repo_path: custom_s.clone(),
            file_pattern: "src/app.rs".into(),
            is_literal: false,
            holder_provider: "claude".into(),
            holder_session: "s_c37".into(),
            reason: "nested checkout".into(),
            expires_at: fut_s.clone(),
            created_at: now_s.clone(),
        })
        .unwrap();
        db.insert_file_lease(&crate::db::AgentFileLease {
            id: "lease_dead_shared_c37".into(),
            repo_path: dead_shared_s.clone(),
            file_pattern: "README.md".into(),
            is_literal: false,
            holder_provider: "claude".into(),
            holder_session: "s_c37".into(),
            reason: "shared sibling".into(),
            expires_at: fut_s,
            created_at: now_s,
        })
        .unwrap();
        let old_ts = (Utc::now() - chrono::Duration::minutes(12)).to_rfc3339();
        // Seed a trusted auto-wake-style queued session on `/P/custom` (`L36-02` item 2: real
        // delivered_msg_ids + delivery_trusted=true!) AND parent cooldown to test M36-03 too!
        let custom_ck_orig = crate::config::canonical_repo_key(&custom_s);
        let parent_ck = crate::config::canonical_repo_key(&parent_s);
        db.insert_agent_message(&AgentMessage {
            id: "msg_h36_01_custom".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: custom_s.clone(),
            subject: "Nested custom work".into(),
            body: "Edit custom only".into(),
            thread_id: "thr_h36_01_custom".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: old_ts.clone(),
        })
        .unwrap();
        let custom_sess = spawn_provider_session_internal(
            db.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: custom_s.clone(),
                project: Some("custom".into()),
                title: "[Auto-Wake] custom".into(),
                prompt: "Work inside custom".into(),
                keep_listening: false,
                allow_parallel: false,
            },
            vec!["msg_h36_01_custom".into()],
            true,
            false,
            Some(&custom_ck_orig),
            &[(custom_s.clone(), Some(custom_ck_orig.clone()), Some(true))],
        )
        .await
        .unwrap();
        // Seed cooldown for BOTH unrelated `/P` AND `/P/custom` + promoted ID for M36-03!
        {
            let mut g = state().lock().unwrap();
            g.last_wake_by_key.insert(("codex".into(), parent_ck.clone()), Instant::now());
            g.last_wake_by_key.insert(("codex".into(), custom_ck_orig.clone()), Instant::now());
            g.promoted_msg_ids.insert("msg_h36_01_custom".into());
        }

        // Now strip `/P/custom/.git` AND `dead_shared/.git`!
        std::fs::remove_dir_all(custom_wt.join(".git")).unwrap();
        std::fs::remove_file(dead_shared.join(".git")).unwrap();
        assert_eq!(
            crate::config::canonical_repo_key(&custom_s),
            parent_ck,
            "Setup: collapsed `/P/custom` now folds to `/P` on disk"
        );

        // H36-02: Before collection detects invalidation, a reply from `codex` using `project="/P"`
        // and the nested session ID MUST NOT ack `msg_h36_01_custom` OR complete `custom_sess`!
        assert_eq!(
            db.ack_replied_peer_messages_for_thread_at(
                "codex",
                "claude",
                &parent_s,
                Some(&custom_sess.id),
                Some(&Utc::now().to_rfc3339()),
                None,
            )
            .unwrap(),
            0,
            "H36-02: Parent `/P` reply MUST NOT acknowledge collapsed nested checkout mission!"
        );
        assert!(
            !db.complete_relay_session_on_verified_reply(
                "codex",
                "claude",
                &parent_s,
                &custom_sess.id,
                Some(crate::db::AgentMessageOutcome::Succeeded),
                "done in parent",
                &Utc::now().to_rfc3339(),
            )
            .unwrap(),
            "H36-02: Parent `/P` reply MUST NOT complete collapsed nested checkout session!"
        );
        assert_eq!(db.get_spawned_session(&custom_sess.id).unwrap().unwrap().status, "queued");

        // M36-01 + M36-03 + L36-02: Collection invalidates `custom_sess` (real trusted delivery!),
        // clears `custom_ck_orig` cooldown & promoted ID, while PRESERVING unrelated `/P` cooldown!
        let q_after_strip = list_validated_queued_dispatches(&db, &tx, Some("codex"), 20);
        assert!(q_after_strip.is_empty());
        let failed_custom = db.get_spawned_session(&custom_sess.id).unwrap().unwrap();
        assert_eq!(failed_custom.status, "failed");
        assert!(!failed_custom.delivery_trusted && failed_custom.delivered_msg_ids.is_empty());
        {
            let g = state().lock().unwrap();
            assert!(!g.promoted_msg_ids.contains("msg_h36_01_custom"), "M36-03: promoted ID cleared");
            assert!(
                !g.last_wake_by_key.contains_key(&("codex".into(), custom_ck_orig.clone())),
                "M36-03: original `/P/custom` cooldown MUST be removed!"
            );
            assert!(
                g.last_wake_by_key.contains_key(&("codex".into(), parent_ck.clone())),
                "M36-03: unrelated parent `/P` cooldown MUST be preserved!"
            );
        }

        // H36-01 + M36-07: Now delete BOTH temporary leases AND reopen SQLite from disk (simulating
        // lease expiry + failed session + fresh patrol/restart!) and rebuild `WatchdogRepoIndex`!
        assert!(db.delete_file_lease("lease_custom_c37").unwrap());
        assert!(db.delete_file_lease("lease_dead_shared_c37").unwrap());
        drop(db);
        let db = Db::open(&db_path).unwrap();
        let mut idx_rebuilt = WatchdogRepoIndex::default();
        for rec in db.list_known_checkouts().unwrap() {
            idx_rebuilt.index_known_checkout(&rec);
        }
        for rp in db.list_distinct_work_order_repo_paths().unwrap() {
            idx_rebuilt.index_repo(None, &rp);
        }
        assert!(idx_rebuilt.resolve(&custom_s).is_none(), "H36-01: `/P/custom` MUST stay blocked after lease expiry & restart!");
        assert!(idx_rebuilt.resolve(&custom_src_s).is_none(), "H36-01: `/P/custom/src` MUST stay blocked!");
        assert!(idx_rebuilt.resolve("custom").is_none(), "H36-01: alias `custom` MUST stay blocked!");
        assert!(idx_rebuilt.resolve("SharedApp").is_none(), "H36-01: `SharedApp` MUST stay ambiguous after dead sibling lease expires!");
        assert_eq!(
            idx_rebuilt.resolve(&parent_src_s).map(|(_, rp)| rp),
            Some(parent_s.clone()),
            "M36-07: Registered ordinary `/P/src` MUST still resolve cleanly to `/P`!"
        );
        assert_eq!(
            idx_rebuilt.resolve(&live_wt_src_s).map(|(_, rp)| rp),
            Some(live_wt_s.clone()),
            "M36-07: Registered ordinary `live/src` MUST still resolve cleanly to `live`!"
        );
        assert!(idx_rebuilt.resolve(&dangling_wt_s).is_none(), "M36-02: dangling gitdir rejected");

        // M36-01: Concurrent `queued -> running` Relay ACK MUST NOT be overwritten by collection!
        db.insert_agent_message(&AgentMessage {
            id: "msg_running_race".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: live_wt_s.clone(),
            subject: "Running race msg".into(),
            body: "work".into(),
            thread_id: "thr_running_race".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: old_ts.clone(),
        })
        .unwrap();
        let run_sess = spawn_provider_session_internal(
            db.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: live_wt_s.clone(),
                project: Some("live".into()),
                title: "Running race test".into(),
                prompt: "Stay running".into(),
                keep_listening: false,
                allow_parallel: true,
            },
            vec!["msg_running_race".into()],
            true,
            false,
            None,
            &[],
        )
        .await
        .unwrap();
        let run_tok = claim_queued_session(&db, &run_sess.id);
        let _ = ack_spawned_session(
            &db,
            &tx,
            &run_sess.id,
            AckSpawnedSessionReq {
                status: "running".into(),
                external_session_id: Some("tab_live_1".into()),
                output_summary: None,
                error: None,
                claim_token: Some(run_tok),
            },
        )
        .unwrap();
        let check_running = db
            .collect_or_invalidate_queued_dispatch_atomic(&run_sess.id, &Utc::now().to_rfc3339())
            .unwrap();
        assert!(matches!(check_running, crate::db::QueuedDispatchCheckResult::NoLongerQueued));
        let still_running = db.get_spawned_session(&run_sess.id).unwrap().unwrap();
        assert_eq!(still_running.status, "running", "M36-01: Collection MUST NEVER fail an already-running session!");
        assert!(still_running.delivery_trusted && still_running.delivered_msg_ids == vec!["msg_running_race".to_string()]);

        // M36-02 + CL-L36-01: (a) Top-level repo losing `.git` before collection is invalidated, AND
        // (b) Legacy unmigrated row (`checkout_canon_key = NULL`, `checkout_requires_git = NULL`) is rejected!
        let top_sess = spawn_provider_session(
            db.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: top_repo_s.clone(),
                project: None,
                title: "Top-level git repo".into(),
                prompt: "Run in TopLevelRepo".into(),
                keep_listening: false,
                allow_parallel: true,
            },
        )
        .await
        .unwrap();
        std::fs::remove_dir_all(top_repo.join(".git")).unwrap();
        let top_check = db
            .collect_or_invalidate_queued_dispatch_atomic(&top_sess.id, &Utc::now().to_rfc3339())
            .unwrap();
        assert!(
            matches!(top_check, crate::db::QueuedDispatchCheckResult::Invalidated { .. }),
            "M36-02 / CL-L36-01: Top-level Git repo losing `.git` MUST be invalidated at collection time!"
        );
        // Legacy row with NULL expected checkout metadata -> conservatively invalidated!
        let legacy_db = Db::open(&base.join("c37_legacy.db")).unwrap();
        {
            let conn = rusqlite::Connection::open(base.join("c37_legacy.db")).unwrap();
            conn.execute(
                "INSERT INTO spawned_sessions (
                    id, target_provider, requested_by, repo_path, project, title, prompt,
                    mode, status, created_at, delivered_msg_ids, delivery_trusted,
                    checkout_canon_key, checkout_requires_git
                 ) VALUES ('ses_legacy_null', 'codex', 'claude', ?1, 'ParentP', 'Legacy', 'p',
                           'antigravity_queue', 'queued', ?2, '[\"m_leg\"]', 1, NULL, NULL)",
                rusqlite::params![parent_s, old_ts],
            )
            .unwrap();
        }
        let leg_check = legacy_db
            .collect_or_invalidate_queued_dispatch_atomic("ses_legacy_null", &Utc::now().to_rfc3339())
            .unwrap();
        assert!(
            matches!(leg_check, crate::db::QueuedDispatchCheckResult::Invalidated { .. }),
            "M36-02: Unverifiable legacy row with NULL checkout metadata MUST fail conservatively!"
        );

        // M36-04 + L36-02 item 1: Test BOTH orderings + >600 revocations with ZERO eviction hazard!
        let m36_04_wk = ("codex".to_string(), format!("m3604_ck_{}", &Uuid::new_v4().simple().to_string()[..6]));
        // Ordering A: Promotion BEFORE Failure -> commit sets state, then failure cleanly removes it!
        let sess_p_first = SpawnedSession {
            id: "ses_c37_promo_first".into(),
            target_provider: "codex".into(),
            requested_by: "claude".into(),
            model: None,
            repo_path: parent_s.clone(),
            project: "ParentP".into(),
            title: "[Auto-Wake] p-first".into(),
            prompt: "p".into(),
            mode: "antigravity_queue".into(),
            status: "queued".into(),
            external_session_id: None,
            output_summary: None,
            error: None,
            created_at: Utc::now().to_rfc3339(),
            started_at: None,
            finished_at: None,
            delivered_msg_ids: vec!["msg_c37_p_first".into()],
            delivery_trusted: true,
        };
        db.insert_spawned_session(&sess_p_first).unwrap();
        let mut g_pf = WakeReservationGuard::new(("codex".into(), parent_ck.clone()));
        assert!(commit_watchdog_dispatch_promotion(
            &db,
            &sess_p_first,
            &("codex".into(), parent_ck.clone()),
            &["msg_c37_p_first".to_string()],
            "promoted".into(),
            &mut g_pf,
        ));
        assert!(state().lock().unwrap().promoted_msg_ids.contains("msg_c37_p_first"));
        let _ = ack_spawned_session(
            &db,
            &tx,
            &sess_p_first.id,
            AckSpawnedSessionReq {
                status: "failed".into(),
                external_session_id: None,
                output_summary: None,
                error: Some("failed after promotion".into()),
                claim_token: None,
            },
        )
        .unwrap();
        {
            let g = state().lock().unwrap();
            assert!(!g.promoted_msg_ids.contains("msg_c37_p_first"), "M36-04 Ordering A: promoted ID removed");
            assert!(!g.last_wake_by_key.contains_key(&("codex".into(), parent_ck.clone())), "M36-04 Ordering A: cooldown removed");
        }
        // Ordering B: Failure BEFORE Promotion + 600 real non-empty revocations (NO eviction hazard!)
        let sess_f_first = SpawnedSession {
            id: "ses_c37_fail_first".into(),
            delivered_msg_ids: vec!["msg_c37_f_first".into()],
            ..sess_p_first.clone()
        };
        db.insert_spawned_session(&sess_f_first).unwrap();
        let _ = ack_spawned_session(
            &db,
            &tx,
            &sess_f_first.id,
            AckSpawnedSessionReq {
                status: "failed".into(),
                external_session_id: None,
                output_summary: None,
                error: Some("failed before promotion".into()),
                claim_token: None,
            },
        )
        .unwrap();
        for i in 0..600 {
            let ck_i = format!("other_ck_{i}");
            let mid_i = format!("msg_evict_{i}");
            {
                let mut g = state().lock().unwrap();
                g.promoted_msg_ids.insert(mid_i.clone());
                g.last_wake_by_key.insert(("codex".into(), ck_i.clone()), Instant::now());
            }
            restore_uncollected_delivery_eligibility("codex", &ck_i, &[mid_i]);
        }
        let mut g_ff = WakeReservationGuard::new(m36_04_wk.clone());
        assert!(
            !commit_watchdog_dispatch_promotion(
                &db,
                &sess_f_first,
                &m36_04_wk,
                &["msg_c37_f_first".to_string()],
                "must not commit".into(),
                &mut g_ff,
            ),
            "M36-04 Ordering B: Failure BEFORE promotion MUST stay blocked even after 600 revocations!"
        );
        assert!(!state().lock().unwrap().promoted_msg_ids.contains("msg_c37_f_first"));

        // M36-05 + L36-02 item 4: 100% parity between immediate ack and sweep across ALL 6 cases!
        let t1 = (Utc::now() - chrono::Duration::minutes(20)).to_rfc3339();
        let t2 = (Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
        let t3 = (Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
        // (1) Codex replying to Claude -> `all` broadcast: ACCEPT in BOTH immediate AND sweep!
        let db_sw = Db::open(&base.join("c37_m36_05.db")).unwrap();
        db_sw.insert_agent_message(&AgentMessage {
            id: "m_bcast_imm".into(),
            from_provider: "claude".into(),
            to_provider: "all".into(),
            project: parent_s.clone(),
            subject: "Bcast".into(),
            body: "b".into(),
            thread_id: "thr_b1".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t1.clone(),
        }).unwrap();
        assert_eq!(db_sw.ack_replied_peer_messages_for_thread_at("codex", "claude", &parent_s, None, Some(&t2), Some("r_bcast_imm")).unwrap(), 1);
        db_sw.insert_agent_message(&AgentMessage {
            id: "m_bcast_sw".into(),
            from_provider: "claude".into(),
            to_provider: "all".into(),
            project: live_wt_s.clone(),
            subject: "Bcast sweep".into(),
            body: "b".into(),
            thread_id: "thr_b2".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t1.clone(),
        }).unwrap();
        db_sw.insert_agent_message(&AgentMessage {
            id: "m_bcast_sw_reply".into(),
            from_provider: "codex".into(),
            to_provider: "claude".into(),
            project: live_wt_s.clone(),
            subject: "Re: Bcast sweep".into(),
            body: "ack".into(),
            thread_id: "thr_b2".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t2.clone(),
        }).unwrap();
        // (2) Self-reply `openai -> codex` answering `codex -> openai`: REJECT in BOTH!
        db_sw.insert_agent_message(&AgentMessage {
            id: "m_self_task".into(),
            from_provider: "codex".into(),
            to_provider: "openai".into(),
            project: live_shared_s.clone(),
            subject: "Self task".into(),
            body: "s".into(),
            thread_id: "thr_self".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t1.clone(),
        }).unwrap();
        db_sw.insert_agent_message(&AgentMessage {
            id: "m_self_reply".into(),
            from_provider: "openai".into(),
            to_provider: "codex".into(),
            project: live_shared_s.clone(),
            subject: "Self reply".into(),
            body: "r".into(),
            thread_id: "thr_self".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t2.clone(),
        }).unwrap();
        assert_eq!(db_sw.ack_replied_peer_messages_for_thread_at("openai", "codex", &live_shared_s, None, Some(&t2), Some("r_self")).unwrap(), 0);
        // (3) Alias in sweep: `gemini` replying to `claude -> antigravity` ACCEPTED!
        db_sw.insert_agent_message(&AgentMessage {
            id: "m_alias_sw".into(),
            from_provider: "claude".into(),
            to_provider: "antigravity".into(),
            project: "AliasSweepProj".into(),
            subject: "Alias task".into(),
            body: "a".into(),
            thread_id: "thr_asw".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t1.clone(),
        }).unwrap();
        db_sw.insert_agent_message(&AgentMessage {
            id: "m_alias_sw_reply".into(),
            from_provider: "gemini".into(),
            to_provider: "claude".into(),
            project: "AliasSweepProj".into(),
            subject: "Re: Alias task".into(),
            body: "done".into(),
            thread_id: "thr_asw".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t2.clone(),
        }).unwrap();
        // (4) Chronological race: newer unread task (`t3`) MUST NOT be acked by older reply (`t2`)!
        db_sw.insert_agent_message(&AgentMessage {
            id: "m_newer_task".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: "ChronoProj".into(),
            subject: "Newer task".into(),
            body: "later".into(),
            thread_id: "thr_chrono".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t3.clone(),
        }).unwrap();
        // Insert actual older reply (`t2`) for ChronoProj too so sweep tests chronological rejection non-vacuously (CL-L37-05 / L37-02)!
        db_sw.insert_agent_message(&AgentMessage {
            id: "m_older_chrono_reply".into(),
            from_provider: "codex".into(),
            to_provider: "claude".into(),
            project: "ChronoProj".into(),
            subject: "Older reply".into(),
            body: "earlier".into(),
            thread_id: "thr_chrono".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "read".into(),
            created_at: t2.clone(),
        }).unwrap();
        assert_eq!(
            db_sw.ack_replied_peer_messages_for_thread_at("codex", "claude", "ChronoProj", None, Some(&t2), Some("m_older_chrono_reply")).unwrap(),
            0,
            "M36-05: Delayed older reply (`t2`) MUST NOT acknowledge newer unread task (`t3`)!"
        );
        let healed_sw = sweep_replied_peer_messages(&db_sw);
        assert_eq!(healed_sw, 2, "M36-05: Sweep heals broadcast + alias ONLY (not self-reply or newer task)!");
        let unread_ids: Vec<String> = db_sw
            .list_agent_messages(None, true, 50)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(!unread_ids.contains(&"m_bcast_sw".to_string()), "M36-05: Broadcast acked in sweep");
        assert!(!unread_ids.contains(&"m_alias_sw".to_string()), "M36-05: Alias acked in sweep");
        assert!(unread_ids.contains(&"m_self_task".to_string()), "M36-05: Self-reply NOT acked in sweep");
        assert!(unread_ids.contains(&"m_newer_task".to_string()), "M36-05: Newer task still unread");

        // M36-06: Strict top-level JSON boundary Claude classifier rejects ALL 3 malformed payloads!
        for (label, payload) in [
            ("nested-inside-truncated-error", r#"{"is_error":true,"data":{"result":"inner"}"#),
            ("old-result-then-null-result", r#"{"result":"old"}{"type":"result","result":null}"#),
            ("valid-then-truncated-error", r#"{"type":"result","result":"ok"}{"is_error":true,"result":"trunc"#),
        ] {
            assert!(
                providers::classify_autonomous_cli_outcome("claude", true, Some(0), payload, "", None, "", None)
                    .is_err(),
                "M36-06: Strict Claude classifier MUST reject `{label}`!"
            );
        }

        // L36-01: Atomic queued spawn notification + exact `[Spawn {sid}]` subject retirement!
        let l36_sess = spawn_provider_session(
            db.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: parent_s.clone(),
                project: None,
                title: "Atomic spawn notice".into(),
                prompt: "Work".into(),
                keep_listening: false,
                allow_parallel: true,
            },
        )
        .await
        .unwrap();
        // Insert an unrelated `[Spawn other_id]` sharing the same thread_id!
        db.insert_agent_message(&AgentMessage {
            id: "msg_unrelated_spawn_subj".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: parent_s.clone(),
            subject: "[Spawn ses_other_id] Unrelated notice".into(),
            body: "keep me".into(),
            thread_id: l36_sess.id.clone(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: Utc::now().to_rfc3339(),
        })
        .unwrap();
        let _ = ack_spawned_session(
            &db,
            &tx,
            &l36_sess.id,
            AckSpawnedSessionReq {
                status: "failed".into(),
                external_session_id: None,
                output_summary: None,
                error: Some("revoked".into()),
                claim_token: None,
            },
        )
        .unwrap();
        let codex_unread = db.list_agent_messages(Some("codex"), true, 50).unwrap();
        assert!(
            !codex_unread
                .iter()
                .any(|m| m.thread_id == l36_sess.id && m.subject.starts_with(&format!("[Spawn {}] ", l36_sess.id))),
            "L36-01: Exact `[Spawn {}]` notice MUST be retired on revocation!",
            l36_sess.id
        );
        assert!(
            codex_unread.iter().any(|m| m.id == "msg_unrelated_spawn_subj"),
            "L36-01: Unrelated `[Spawn other_id]` sharing thread_id MUST NOT be retired!"
        );

        // L36-02 item 5: Real MCP `handle_rpc` `equinox_spawn_session` omitting `requested_by`
        // defaults to `"dashboard"` and completes cleanly!
        let cfg_lock = Arc::new(tokio::sync::RwLock::new(cfg.clone()));
        let rpc_res = crate::mcp::handle_rpc(
            json!({
                "jsonrpc": "2.0",
                "id": 37,
                "method": "tools/call",
                "params": {
                    "name": "equinox_spawn_session",
                    "arguments": {
                        "target_provider": "codex",
                        "repo_path": live_shared_s,
                        "title": "MCP default requester test",
                        "prompt": "Verify omitted requested_by defaults to dashboard",
                        "allow_parallel": true
                    }
                }
            }),
            &db,
            &cfg_lock,
            &engine,
            &tx,
        )
        .await
        .unwrap();
        assert!(rpc_res.get("error").is_none(), "L36-02: MCP spawn without requested_by should succeed: {rpc_res}");
        let mcp_sess = db
            .list_spawned_sessions(20)
            .unwrap()
            .into_iter()
            .find(|s| s.title == "MCP default requester test")
            .expect("L36-02: MCP-spawned session must exist in SQLite");
        assert_eq!(mcp_sess.requested_by, "dashboard", "L36-02: Omitted MCP `requested_by` MUST default to `dashboard`!");
        let mcp_tok = claim_queued_session(&db, &mcp_sess.id);
        let _ = ack_spawned_session(
            &db,
            &tx,
            &mcp_sess.id,
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: Some("conv_mcp_l36".into()),
                output_summary: None,
                error: None,
                claim_token: Some(mcp_tok.clone()),
            },
        )
        .unwrap();
        let _ = orchestrator::send_agent_message(
            &db,
            &tx,
            SendAgentMsgReq {
                from_provider: "codex".into(),
                to_provider: "dashboard".into(),
                project: Some(live_shared_s.clone()),
                subject: "MCP default completed".into(),
                body: "OK".into(),
                thread_id: Some(mcp_sess.id.clone()),
                kind: None,
                session_outcome: Some(crate::db::AgentMessageOutcome::Succeeded),
                session_claim_token: Some(mcp_tok),
            },
        )
        .unwrap();
        assert_eq!(db.get_spawned_session(&mcp_sess.id).unwrap().unwrap().status, "succeeded");

        drop(db);
        drop(legacy_db);
        drop(db_sw);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn cycle38_h37_01_03_m37_01_07_l37_01_02_hardening_suite() {
        let base = std::env::temp_dir().join(format!("eq_c38_{}", &Uuid::new_v4().simple().to_string()[..8]));
        let parent_p = base.join("ParentP");
        let parent_src = parent_p.join("src");
        let desc_child = parent_p.join("ChildC");
        let desc_child_src = desc_child.join("src");
        let alias_child = parent_p.join("AliasC");
        let other_blue = base.join("OtherRoot").join("OtherBlue");
        let collapse_child = parent_p.join("CollapseChild");
        let empty_git_dir = parent_p.join("EmptyGitFake");
        let unrelated_target = base.join("UnrelatedNotGit");
        let fake_gitdir_wt = parent_p.join(".equinox-worktrees").join("fake_unrelated");
        let wt_a = parent_p.join(".equinox-worktrees").join("wt_a");
        let wt_hijack = parent_p.join(".equinox-worktrees").join("wt_hijack");
        for d in [
            &parent_src,
            &desc_child_src,
            &alias_child,
            &other_blue,
            &collapse_child,
            &empty_git_dir,
            &unrelated_target,
            &fake_gitdir_wt,
            &wt_hijack,
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        init_mock_git_repo(&parent_p);
        init_mock_git_repo(&desc_child);
        init_mock_git_repo(&alias_child);
        init_mock_git_repo(&other_blue);
        init_mock_git_repo(&collapse_child);
        init_mock_linked_worktree(&parent_p, &wt_a, "wt_a");
        // M37-01 adversarial fixtures:
        // (1) Empty `.git` directory (no HEAD/objects) -> rejected without walking to parent!
        std::fs::create_dir_all(empty_git_dir.join(".git")).unwrap();
        // (2) `.git` file pointing to unrelated existing directory -> rejected!
        std::fs::write(
            fake_gitdir_wt.join(".git"),
            format!("gitdir: {}\n", unrelated_target.to_string_lossy().replace('\\', "/")),
        )
        .unwrap();
        // (3) `.git` file hijacking another valid worktree's admin dir (`wt_a`) -> rejected!
        let wt_a_admin = std::fs::canonicalize(parent_p.join(".git").join("worktrees").join("wt_a")).unwrap();
        std::fs::write(
            wt_hijack.join(".git"),
            format!("gitdir: {}\n", wt_a_admin.to_string_lossy().replace('\\', "/")),
        )
        .unwrap();

        assert!(crate::config::resolve_git_toplevel_path(&parent_p).is_some());
        assert!(crate::config::resolve_git_toplevel_path(&wt_a).is_some());
        assert!(
            crate::config::resolve_git_toplevel_path(&empty_git_dir).is_none(),
            "M37-01: Empty `.git` dir MUST be rejected without walking into parent!"
        );
        assert!(
            crate::config::resolve_git_toplevel_path(&fake_gitdir_wt).is_none(),
            "M37-01: `gitdir:` pointing to unrelated dir MUST be rejected!"
        );
        assert!(
            crate::config::resolve_git_toplevel_path(&wt_hijack).is_none(),
            "M37-01: `gitdir:` pointing to another checkout's worktree metadata MUST be rejected!"
        );

        let parent_s = parent_p.to_string_lossy().to_string();
        let parent_src_s = parent_src.to_string_lossy().to_string();
        let desc_child_s = desc_child.to_string_lossy().to_string();
        let desc_child_src_s = desc_child_src.to_string_lossy().to_string();
        let alias_child_s = alias_child.to_string_lossy().to_string();
        let other_blue_s = other_blue.to_string_lossy().to_string();
        let collapse_child_s = collapse_child.to_string_lossy().to_string();
        let wt_a_s = wt_a.to_string_lossy().to_string();

        let db_path = base.join("c38.db");
        let db = Db::open(&db_path).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _rx) = broadcast::channel::<String>(32);

        // H37-01-A: Register ONLY `/P` and descendant `/P/ChildC/src` (NEVER `/P/ChildC` directly!)
        db.record_known_checkout(&parent_s, Some("ParentP")).unwrap();
        db.record_known_checkout(&desc_child_src_s, None).unwrap();
        // H37-01-B: Register `/P/AliasC` as `"Blue"`, THEN reobserve with basename `"AliasC"`!
        db.record_known_checkout(&alias_child_s, Some("Blue")).unwrap();
        db.record_known_checkout(&alias_child_s, Some("AliasC")).unwrap();
        db.record_known_checkout(&other_blue_s, Some("Blue")).unwrap();

        // Strip BOTH nested `.git` directories & reobserve `/P/ChildC/src` after collapse!
        std::fs::remove_dir_all(desc_child.join(".git")).unwrap();
        std::fs::remove_dir_all(alias_child.join(".git")).unwrap();
        db.record_known_checkout(&desc_child_src_s, None).unwrap();
        drop(db);
        let db = Db::open(&db_path).unwrap();
        let mut idx = WatchdogRepoIndex::default();
        for rec in db.list_known_checkouts().unwrap() {
            idx.index_known_checkout(&rec);
        }
        assert!(idx.resolve(&desc_child_s).is_none(), "H37-01-A: Descendant-only `/P/ChildC` MUST stay blocked after collapse!");
        assert!(idx.resolve(&desc_child_src_s).is_none(), "H37-01-A: Descendant `/P/ChildC/src` MUST stay blocked after collapse!");
        assert!(idx.resolve("ChildC").is_none(), "H37-01-A: Alias `ChildC` MUST stay blocked!");
        assert!(idx.resolve("Blue").is_none(), "H37-01-B: Historical alias `Blue` MUST stay ambiguous (never overwritten by basename `AliasC`)!");
        assert!(idx.resolve("AliasC").is_none(), "H37-01-B: Basename `AliasC` MUST stay blocked!");
        assert_eq!(idx.resolve(&parent_src_s).map(|(_, rp)| rp), Some(parent_s.clone()));

        // H37-02: Ordinary ProjectFallback & Sweep collapse protection + Positive External Relay ACK validation!
        let t_old = (Utc::now() - chrono::Duration::minutes(15)).to_rfc3339();
        db.insert_agent_message(&AgentMessage {
            id: "msg_h37_02_child".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: collapse_child_s.clone(),
            subject: "Child mission".into(),
            body: "Work inside CollapseChild only".into(),
            thread_id: "thr_h37_02_child".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t_old.clone(),
        })
        .unwrap();
        let collapse_sess = spawn_provider_session_internal(
            db.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: collapse_child_s.clone(),
                project: Some("CollapseChild".into()),
                title: "CollapseChild mission".into(),
                prompt: "Run".into(),
                keep_listening: false,
                allow_parallel: true,
            },
            vec!["msg_h37_02_child".into()],
            true,
            false,
            None,
            &[],
        )
        .await
        .unwrap();
        // Claim the session BEFORE collapse, then strip `CollapseChild/.git`!
        let collapse_tok = claim_queued_session(&db, &collapse_sess.id);
        std::fs::remove_dir_all(collapse_child.join(".git")).unwrap();
        // Parent `/P` reply via ordinary `ProjectFallback` (`thr_ordinary`, NOT `ses_*`!) MUST ack 0!
        let _ = orchestrator::send_agent_message(
            &db,
            &tx,
            SendAgentMsgReq {
                from_provider: "codex".into(),
                to_provider: "claude".into(),
                project: Some(parent_s.clone()),
                subject: "Done in parent".into(),
                body: "Parent reply".into(),
                thread_id: Some("thr_ordinary_parent".into()),
                kind: None,
                session_outcome: None,
                session_claim_token: None,
            },
        )
        .unwrap();
        assert_eq!(sweep_replied_peer_messages(&db), 0);
        let unread_after_parent: Vec<String> = db
            .list_agent_messages(Some("codex"), true, 50)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(
            unread_after_parent.contains(&"msg_h37_02_child".to_string()),
            "H37-02: Ordinary parent reply MUST NOT ack collapsed child mission!"
        );
        assert!(
            db.list_agent_messages(Some("codex"), true, 50)
                .unwrap()
                .iter()
                .any(|m| m.thread_id == collapse_sess.id && m.subject.starts_with("[Spawn ")),
            "H37-02: Ordinary parent reply MUST NOT ack child `[Spawn]` notification!"
        );
        // Positive external Relay ACK on collapsed checkout MUST fail with CheckoutInvalidated!
        for pos_status in ["dispatched_to_app", "running", "succeeded"] {
            let err = ack_spawned_session(
                &db,
                &tx,
                &collapse_sess.id,
                AckSpawnedSessionReq {
                    status: pos_status.into(),
                    external_session_id: Some("conv_bad".into()),
                    output_summary: None,
                    error: None,
                    claim_token: Some(collapse_tok.clone()),
                },
            )
            .expect_err("H37-02: Positive external Relay ACK MUST reject invalidated checkout!");
            assert!(matches!(err, crate::db::SessionTransitionError::CheckoutInvalidated { .. }));
        }
        // Reporting failure against invalidated checkout with valid claim_token MUST still succeed!
        let failed_ok = ack_spawned_session(
            &db,
            &tx,
            &collapse_sess.id,
            AckSpawnedSessionReq {
                status: "failed".into(),
                external_session_id: None,
                output_summary: None,
                error: Some("Checkout disappeared before launch".into()),
                claim_token: Some(collapse_tok),
            },
        )
        .unwrap();
        assert_eq!(failed_ok.status, "failed");
        assert!(!failed_ok.delivery_trusted && failed_ok.delivered_msg_ids.is_empty());

        // H37-03: Exclusive atomic Relay claim, overlapping collectors, FIFO order, idempotency,
        // immutable `external_session_id`, and claim-expiry recovery!
        let db_clm = Db::open(&base.join("c38_claim.db")).unwrap();
        let s1 = spawn_provider_session(
            db_clm.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: parent_s.clone(),
                project: None,
                title: "FIFO #1 oldest".into(),
                prompt: "p1".into(),
                keep_listening: false,
                allow_parallel: true,
            },
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        let s2 = spawn_provider_session(
            db_clm.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: wt_a_s.clone(),
                project: None,
                title: "FIFO #2 newer".into(),
                prompt: "p2".into(),
                keep_listening: false,
                allow_parallel: true,
            },
        )
        .await
        .unwrap();
        // Collector A collects with limit=1 -> MUST receive oldest `s1` (FIFO!) with exclusive claim_token!
        let col_a = list_validated_queued_dispatches(&db_clm, &tx, Some("codex"), 1);
        assert_eq!(col_a.len(), 1);
        assert_eq!(col_a[0].session.id, s1.id, "FIFO: Oldest queued session must be claimed first!");
        let tok_a1 = col_a[0].claim_token.clone();
        // Overlapping Collector B collects with limit=10 -> MUST ONLY receive `s2` (NEVER `s1`!)
        let col_b = list_validated_queued_dispatches(&db_clm, &tx, Some("codex"), 10);
        assert_eq!(col_b.len(), 1);
        assert_eq!(col_b[0].session.id, s2.id, "H37-03: Concurrent collector MUST NOT receive already-claimed `s1`!");
        let tok_b2 = col_b[0].claim_token.clone();
        // Third overlapping collector gets 0 rows!
        assert!(list_validated_queued_dispatches(&db_clm, &tx, Some("codex"), 10).is_empty());
        // Wrong/missing claim_token on `s1` rejected with ClaimConflict!
        assert!(matches!(
            ack_spawned_session(
                &db_clm,
                &tx,
                &s1.id,
                AckSpawnedSessionReq {
                    status: "dispatched_to_app".into(),
                    external_session_id: Some("conv_steal".into()),
                    output_summary: None,
                    error: None,
                    claim_token: Some("clm_wrong".into()),
                },
            ),
            Err(crate::db::SessionTransitionError::ClaimConflict { .. })
        ));
        // Owning Collector A ACKs `s1` with `conv1` -> OK, and idempotent retry with `conv1` -> OK!
        let ack1 = ack_spawned_session(
            &db_clm,
            &tx,
            &s1.id,
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: Some("conv1".into()),
                output_summary: None,
                error: None,
                claim_token: Some(tok_a1.clone()),
            },
        )
        .unwrap();
        assert_eq!(ack1.external_session_id.as_deref(), Some("conv1"));
        let ack1_idem = ack_spawned_session(
            &db_clm,
            &tx,
            &s1.id,
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: Some("conv1".into()),
                output_summary: None,
                error: None,
                claim_token: Some(tok_a1.clone()),
            },
        )
        .unwrap();
        assert_eq!(ack1_idem.external_session_id.as_deref(), Some("conv1"));
        // Overwriting established `conv1` with `conv2` REJECTED with ExternalSessionConflict!
        assert!(matches!(
            ack_spawned_session(
                &db_clm,
                &tx,
                &s1.id,
                AckSpawnedSessionReq {
                    status: "dispatched_to_app".into(),
                    external_session_id: Some("conv2".into()),
                    output_summary: None,
                    error: None,
                    claim_token: Some(tok_a1),
                },
            ),
            Err(crate::db::SessionTransitionError::ExternalSessionConflict { .. })
        ));
        // Expire `s2`'s claim -> Collector C cleanly reclaims `s2`, while stale `tok_b2` is rejected!
        {
            let conn = rusqlite::Connection::open(base.join("c38_claim.db")).unwrap();
            let past_exp = (Utc::now() - chrono::Duration::seconds(120)).to_rfc3339();
            conn.execute(
                "UPDATE spawned_sessions SET claim_expires_at = ?2 WHERE id = ?1",
                rusqlite::params![s2.id, past_exp],
            )
            .unwrap();
        }
        let col_c = list_validated_queued_dispatches(&db_clm, &tx, Some("codex"), 10);
        assert_eq!(col_c.len(), 1);
        assert_eq!(col_c[0].session.id, s2.id);
        let tok_c2 = col_c[0].claim_token.clone();
        assert_ne!(tok_c2, tok_b2);
        assert!(matches!(
            ack_spawned_session(
                &db_clm,
                &tx,
                &s2.id,
                AckSpawnedSessionReq {
                    status: "dispatched_to_app".into(),
                    external_session_id: Some("conv_old_b".into()),
                    output_summary: None,
                    error: None,
                    claim_token: Some(tok_b2),
                },
            ),
            Err(crate::db::SessionTransitionError::ClaimConflict { .. })
        ));

        // M37-02 + CL-L37-02: Predecessor Cycle 36 SQLite schema migration MUST NOT promote a
        // standalone non-Git directory to `had_own_git_root = 1` across repeated opens!
        let nongit_dir = base.join("StandaloneNonGit");
        std::fs::create_dir_all(&nongit_dir).unwrap();
        let nongit_s = nongit_dir.to_string_lossy().to_string();
        let nongit_ck = crate::config::canonical_repo_key(&nongit_s);
        let mig_path = base.join("c36_predecessor.db");
        {
            let raw = rusqlite::Connection::open(&mig_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE spawned_sessions (
                    id TEXT PRIMARY KEY, target_provider TEXT NOT NULL, requested_by TEXT NOT NULL,
                    model TEXT, repo_path TEXT NOT NULL, project TEXT NOT NULL DEFAULT 'global',
                    title TEXT NOT NULL, prompt TEXT NOT NULL, mode TEXT NOT NULL DEFAULT 'cli_autonomous',
                    status TEXT NOT NULL DEFAULT 'queued', external_session_id TEXT, output_summary TEXT,
                    error TEXT, created_at TEXT NOT NULL, started_at TEXT, finished_at TEXT,
                    delivered_msg_ids TEXT NOT NULL DEFAULT '[]', delivery_trusted INTEGER NOT NULL DEFAULT 0,
                    state_updated_at TEXT, checkout_canon_key TEXT
                 );",
            )
            .unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (
                    id, target_provider, requested_by, repo_path, project, title, prompt,
                    mode, status, created_at, checkout_canon_key
                 ) VALUES ('ses_c36_nongit', 'codex', 'claude', ?1, 'StandaloneNonGit', 'T', 'P',
                           'antigravity_queue', 'queued', ?2, ?3)",
                rusqlite::params![nongit_s, t_old, nongit_ck],
            )
            .unwrap();
        }
        for _ in 0..2 {
            let mdb = Db::open(&mig_path).unwrap();
            let kcs = mdb.list_known_checkouts().unwrap();
            let rec = kcs
                .iter()
                .find(|r| r.repo_path == nongit_s)
                .expect("Migrated non-Git dir should appear in known_checkouts");
            assert!(
                !rec.had_own_git_root,
                "M37-02: Legacy NULL `checkout_requires_git` MUST NOT promote non-Git dir to `had_own_git_root=true`!"
            );
            let mut mig_idx = WatchdogRepoIndex::default();
            mig_idx.index_known_checkout(rec);
            assert_eq!(mig_idx.resolve(&nongit_s).map(|(_, rp)| rp), Some(nongit_s.clone()));
            drop(mdb);
        }

        // M37-03: Fail-closed persistence (trigger failure rolls back session + notification!)
        // AND fail-closed watchdog patrol when `known_checkouts` cannot be loaded!
        let fail_db_path = base.join("c38_failclosed.db");
        let fail_db = Db::open(&fail_db_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&fail_db_path).unwrap();
            raw.execute_batch(
                "CREATE TRIGGER fail_kc_insert BEFORE INSERT ON known_checkouts
                 BEGIN SELECT RAISE(ABORT, 'simulated disk error'); END;",
            )
            .unwrap();
        }
        let fail_res = spawn_provider_session(
            fail_db.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: parent_s.clone(),
                project: None,
                title: "Must roll back".into(),
                prompt: "Work".into(),
                keep_listening: false,
                allow_parallel: true,
            },
        )
        .await;
        assert!(fail_res.is_err(), "M37-03: `known_checkouts` write failure MUST propagate error!");
        assert!(fail_db.list_spawned_sessions(10).unwrap().is_empty(), "M37-03: Session MUST roll back!");
        assert!(fail_db.list_agent_messages(None, false, 10).unwrap().is_empty(), "M37-03: Spawn notice MUST roll back!");
        // Drop `known_checkouts` table -> watchdog patrol fails closed (0 spawns)!
        {
            let raw = rusqlite::Connection::open(&fail_db_path).unwrap();
            raw.execute_batch("DROP TABLE known_checkouts;").unwrap();
        }
        fail_db
            .insert_agent_message(&AgentMessage {
                id: "msg_drop_kc".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: parent_s.clone(),
                subject: "Unreachable without known_checkouts".into(),
                body: "b".into(),
                thread_id: "thr_drop".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_old.clone(),
            })
            .unwrap();
        run_watchdog_patrol_once(&fail_db, &cfg, &engine, &tx).await;
        assert!(fail_db.list_spawned_sessions(10).unwrap().is_empty(), "M37-03: Patrol MUST fail closed when known_checkouts fails to load!");

        // M37-04 + CL-L37-04: Strict symmetric Claude & Codex structured envelopes!
        for (label, payload) in [
            ("untyped-null-result", r#"[{"result":"old"},{"result":null}]"#),
            ("non-bool-is-error", r#"{"is_error":"true","result":"failed"}"#),
            ("empty-result-string", r#"{"type":"result","result":""}"#),
        ] {
            assert!(
                providers::classify_autonomous_cli_outcome("claude", true, Some(0), payload, "", None, "", None)
                    .is_err(),
                "M37-04: Strict Claude classifier MUST reject `{label}`!"
            );
        }
        let same_env = providers::classify_autonomous_cli_outcome(
            "claude",
            true,
            Some(0),
            "{\"type\":\"result\",\"result\":\"from_A\",\"session_id\":\"A\"}\n{\"session_id\":\"B\"}",
            "",
            None,
            "",
            None,
        )
        .unwrap();
        assert_eq!(
            same_env,
            ("from_A".to_string(), Some("A".to_string())),
            "M37-04: Content and session_id MUST come from the SAME validated result envelope!"
        );
        assert!(
            providers::classify_autonomous_cli_outcome(
                "codex",
                true,
                Some(0),
                "{\"type\":\"turn.completed\"}\n{malformed_jsonl",
                "",
                None,
                "gpt-6.3-astra",
                None,
            )
            .is_err(),
            "M37-04: Codex classifier MUST reject malformed JSONL lines!"
        );
        assert!(
            providers::classify_autonomous_cli_outcome(
                "codex",
                true,
                Some(0),
                "{\"type\":\"thread.started\",\"thread_id\":\"t1\"}",
                "",
                None,
                "gpt-6.3-astra",
                None,
            )
            .is_err(),
            "M37-04: Codex classifier MUST require positive terminal completion evidence!"
        );
        let codex_ok = providers::classify_autonomous_cli_outcome(
            "codex",
            true,
            Some(0),
            "{\"type\":\"thread.started\",\"thread_id\":\"t_ok\"}\n{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"ALL GOOD\"}}\n{\"type\":\"turn.completed\"}",
            "",
            None,
            "gpt-6.3-astra",
            None,
        )
        .unwrap();
        assert_eq!(codex_ok, ("ALL GOOD".to_string(), Some("t_ok".to_string())));

        // M37-05: Fail-closed malformed timestamps, asymmetric equal-timestamp tie-break, AND
        // unbounded sweep beyond 120 newer rows!
        let db_ts = Db::open(&base.join("c38_m37_05.db")).unwrap();
        db_ts.insert_agent_message(&AgentMessage {
            id: "msg_bad_ts".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: "BadTsProj".into(),
            subject: "Malformed ts".into(),
            body: "b".into(),
            thread_id: "thr_bad_ts".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: "not-an-rfc3339-timestamp".into(),
        }).unwrap();
        assert_eq!(
            db_ts.ack_replied_peer_messages_for_thread_at("codex", "claude", "BadTsProj", None, Some(&Utc::now().to_rfc3339()), Some("r_bad")).unwrap(),
            0,
            "M37-05: Malformed stored task timestamp MUST fail closed in immediate ack!"
        );
        // Equal timestamps: `msg_eq_1 < msg_eq_2` -> ONLY `msg_eq_2` can ack `msg_eq_1`, NEVER mutual!
        let t_eq = (Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
        db_ts.insert_agent_message(&AgentMessage {
            id: "msg_eq_1".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: "EqProj".into(),
            subject: "Eq 1".into(),
            body: "a".into(),
            thread_id: "thr_eq".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t_eq.clone(),
        }).unwrap();
        db_ts.insert_agent_message(&AgentMessage {
            id: "msg_eq_2".into(),
            from_provider: "codex".into(),
            to_provider: "claude".into(),
            project: "EqProj".into(),
            subject: "Eq 2".into(),
            body: "b".into(),
            thread_id: "thr_eq".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t_eq.clone(),
        }).unwrap();
        // Beyond 120 newer rows: insert 1 old unread task + 130 newer filler rows + 1 reply!
        let t_ancient = (Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
        db_ts.insert_agent_message(&AgentMessage {
            id: "msg_buried_130".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: "BuriedProj".into(),
            subject: "Buried behind 130 rows".into(),
            body: "old".into(),
            thread_id: "thr_buried".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t_ancient,
        }).unwrap();
        for i in 0..130 {
            db_ts.insert_agent_message(&AgentMessage {
                id: format!("msg_filler_{i:03}"),
                from_provider: "claude".into(),
                to_provider: "gemini".into(),
                project: "FillerProj".into(),
                subject: format!("Filler {i}"),
                body: "noise".into(),
                thread_id: "thr_fill".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "read".into(),
                created_at: (Utc::now() - chrono::Duration::seconds(135 - i as i64)).to_rfc3339(),
            }).unwrap();
        }
        db_ts.insert_agent_message(&AgentMessage {
            id: "msg_buried_reply".into(),
            from_provider: "codex".into(),
            to_provider: "claude".into(),
            project: "BuriedProj".into(),
            subject: "Re: Buried behind 130 rows".into(),
            body: "done".into(),
            thread_id: "thr_buried".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: Utc::now().to_rfc3339(),
        }).unwrap();
        let healed_ts = sweep_replied_peer_messages(&db_ts);
        assert_eq!(healed_ts, 2, "M37-05: Sweep heals `msg_eq_1` (asymmetric tie) + `msg_buried_130` (beyond 120 cap) ONLY!");
        let still_unread_ts: HashSet<String> = db_ts
            .list_agent_messages(None, true, 50)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(still_unread_ts.contains("msg_bad_ts"), "Malformed ts stayed unread");
        assert!(!still_unread_ts.contains("msg_eq_1"), "msg_eq_1 acked by msg_eq_2");
        assert!(still_unread_ts.contains("msg_eq_2"), "Equal timestamp MUST NOT mutually ack msg_eq_2!");
        assert!(!still_unread_ts.contains("msg_buried_130"), "Buried task behind 130 rows MUST be healed by sweep!");

        // M37-06: Live unread revalidation inside dispatch transaction rejects already-read mission!
        let db_m6 = Db::open(&base.join("c38_m37_06.db")).unwrap();
        db_m6.insert_agent_message(&AgentMessage {
            id: "msg_already_read".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: parent_s.clone(),
            subject: "Race task".into(),
            body: "work".into(),
            thread_id: "thr_m6".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "read".into(),
            created_at: t_old.clone(),
        }).unwrap();
        let m6_res = spawn_provider_session_internal(
            db_m6.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: parent_s.clone(),
                project: Some("ParentP".into()),
                title: "[Auto-Wake] stale".into(),
                prompt: "p".into(),
                keep_listening: false,
                allow_parallel: false,
            },
            vec!["msg_already_read".into()],
            true,
            false,
            None,
            &[],
        )
        .await;
        assert!(m6_res.is_err(), "M37-06: Dispatch transaction MUST abort when delivered message is already read!");
        assert!(db_m6.list_spawned_sessions(10).unwrap().is_empty());

        // M37-07: Verbatim POSIX trailing-whitespace preservation in `canonical_reply_project_key`
        // AND legacy NULL `checkout_canon_key` revocation does NOT touch unrelated parent cooldown!
        assert_ne!(
            crate::db::canonical_reply_project_key("/repos/App "),
            crate::db::canonical_reply_project_key("/repos/App"),
            "M37-07: Trailing POSIX path whitespace MUST NOT be trimmed!"
        );
        assert!(
            !crate::config::validate_persisted_session_checkout(&parent_s, Some(&format!("{} ", crate::config::canonical_repo_key(&parent_s))), Some(true)),
            "M37-07: Persisted key comparison MUST NOT trim trailing whitespace!"
        );

        // L37-01 + CL-L37-01: Exact `spawn_notification_msg_id` retirement — wildcard (`_`) and
        // case-folding (`[spawn ...]`) immune!
        let db_l1 = Db::open(&base.join("c38_l37_01.db")).unwrap();
        let l1_sess = spawn_provider_session(
            db_l1.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: parent_s.clone(),
                project: None,
                title: "Exact notice test".into(),
                prompt: "Work".into(),
                keep_listening: false,
                allow_parallel: true,
            },
        )
        .await
        .unwrap();
        let wildcard_equiv_sid = l1_sess.id.replacen('_', "X", 1);
        db_l1.insert_agent_message(&AgentMessage {
            id: "msg_wildcard_equiv".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: parent_s.clone(),
            subject: format!("[Spawn {wildcard_equiv_sid}] Wildcard decoy"),
            body: "keep me".into(),
            thread_id: l1_sess.id.clone(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: Utc::now().to_rfc3339(),
        }).unwrap();
        db_l1.insert_agent_message(&AgentMessage {
            id: "msg_lowercase_decoy".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: parent_s.clone(),
            subject: format!("[spawn {}] Lowercase decoy", l1_sess.id),
            body: "keep me too".into(),
            thread_id: l1_sess.id.clone(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: Utc::now().to_rfc3339(),
        }).unwrap();
        let _ = ack_spawned_session(
            &db_l1,
            &tx,
            &l1_sess.id,
            AckSpawnedSessionReq {
                status: "failed".into(),
                external_session_id: None,
                output_summary: None,
                error: Some("revoked".into()),
                claim_token: None,
            },
        )
        .unwrap();
        let l1_unread: HashSet<String> = db_l1
            .list_agent_messages(Some("codex"), true, 20)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(l1_unread.len(), 2, "L37-01: ONLY the exact owned notification row may be retired!");
        assert!(l1_unread.contains("msg_wildcard_equiv"), "L37-01: `_` LIKE wildcard decoy MUST survive!");
        assert!(l1_unread.contains("msg_lowercase_decoy"), "L37-01: Case-folded `[spawn ...]` decoy MUST survive!");

        drop(db);
        drop(db_clm);
        drop(fail_db);
        drop(db_ts);
        drop(db_m6);
        drop(db_l1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn cycle39_h38_01_04_m38_01_08_l38_01_02_hardening_suite() {
        let base = std::env::temp_dir().join(format!("eq_c39_{}", &Uuid::new_v4().simple().to_string()[..8]));
        let parent_p = base.join("ParentP");
        let parent_src = parent_p.join("src");
        let only_msg_child = parent_p.join("OnlyMsgChild");
        let reply_child = parent_p.join("ReplyChild");
        let bad_head_dir = base.join("BadHeadRepo");
        let main_target_repo = base.join("MainTargetRepo");
        let hijacked_main_wt = base.join("HijackedMainWt");
        let valid_submodule = base.join("ValidSubmodule");
        let valid_sub_admin = main_target_repo.join(".git").join("modules").join("sub");
        let dedup_repo = base.join("DedupRepo");
        let conc_repo = base.join("ConcurrentRepo");
        let race_repo = base.join("RaceRepo");
        let legacy_mig_dir = base.join("LegacyContamNonGit");
        let alias_retry_child = parent_p.join("AliasRetryChild");

        for d in [
            &parent_src,
            &only_msg_child,
            &reply_child,
            &bad_head_dir,
            &main_target_repo,
            &hijacked_main_wt,
            &valid_submodule,
            &dedup_repo,
            &conc_repo,
            &race_repo,
            &legacy_mig_dir,
            &alias_retry_child,
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        init_mock_git_repo(&parent_p);
        init_mock_git_repo(&only_msg_child);
        init_mock_git_repo(&reply_child);
        init_mock_git_repo(&main_target_repo);
        init_mock_git_repo(&dedup_repo);
        init_mock_git_repo(&conc_repo);
        init_mock_git_repo(&race_repo);
        init_mock_git_repo(&alias_retry_child);

        // M38-04 + CL-L38-04: Corrupt HEAD, unowned main `.git` pointer, and valid submodule `.git`!
        std::fs::create_dir_all(bad_head_dir.join(".git").join("objects")).unwrap();
        std::fs::write(bad_head_dir.join(".git").join("HEAD"), "not-a-valid-head\n").unwrap();
        assert_eq!(
            crate::config::inspect_git_checkout_state(&bad_head_dir),
            crate::config::GitCheckoutState::MalformedGit
        );
        assert!(
            !crate::config::validate_checkout_git_integrity(&bad_head_dir),
            "M38-04: Malformed `.git` (bad HEAD) outside worktree container MUST fail integrity!"
        );
        let main_dot_git = std::fs::canonicalize(main_target_repo.join(".git")).unwrap();
        std::fs::write(
            hijacked_main_wt.join(".git"),
            format!("gitdir: {}\n", main_dot_git.to_string_lossy().replace('\\', "/")),
        )
        .unwrap();
        assert_eq!(
            crate::config::inspect_git_checkout_state(&hijacked_main_wt),
            crate::config::GitCheckoutState::MalformedGit,
            "M38-04 + CL-L38-04: `.git` file pointing at another checkout's main `.git` MUST be rejected!"
        );
        assert!(!crate::config::validate_checkout_git_integrity(&hijacked_main_wt));
        // Positive control: genuine submodule with matching `[core] worktree = ...`
        std::fs::create_dir_all(valid_sub_admin.join("objects")).unwrap();
        std::fs::write(
            valid_sub_admin.join("HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();
        let valid_sub_canon = std::fs::canonicalize(&valid_submodule).unwrap();
        std::fs::write(
            valid_sub_admin.join("config"),
            format!("[core]\n\tworktree = {}\n", valid_sub_canon.to_string_lossy().replace('\\', "/")),
        )
        .unwrap();
        let valid_sub_admin_canon = std::fs::canonicalize(&valid_sub_admin).unwrap();
        std::fs::write(
            valid_submodule.join(".git"),
            format!("gitdir: {}\n", valid_sub_admin_canon.to_string_lossy().replace('\\', "/")),
        )
        .unwrap();
        assert!(
            matches!(
                crate::config::inspect_git_checkout_state(&valid_submodule),
                crate::config::GitCheckoutState::ValidGitRoot(_)
            ),
            "M38-04: Valid submodule with detached 40-hex HEAD & matching `core.worktree` MUST pass!"
        );
        assert_eq!(
            crate::config::inspect_git_checkout_state(&legacy_mig_dir),
            crate::config::GitCheckoutState::ConfirmedNonGit
        );

        let parent_s = parent_p.to_string_lossy().to_string();
        let parent_src_s = parent_src.to_string_lossy().to_string();
        let only_msg_child_s = only_msg_child.to_string_lossy().to_string();
        let reply_child_s = reply_child.to_string_lossy().to_string();
        let dedup_s = dedup_repo.to_string_lossy().to_string();
        let conc_s = conc_repo.to_string_lossy().to_string();
        let race_s = race_repo.to_string_lossy().to_string();
        let legacy_mig_s = legacy_mig_dir.to_string_lossy().to_string();
        let alias_retry_s = alias_retry_child.to_string_lossy().to_string();

        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _rx) = broadcast::channel::<String>(32);
        let t_old = (Utc::now() - chrono::Duration::minutes(15)).to_rfc3339();

        // H38-01: Path-addressed message to `/P/OnlyMsgChild` (NEVER registered in known_checkouts!)
        // collapses onto registered `/P` -> Watchdog AND SQLite transaction MUST refuse `/P` dispatch!
        let db_h1 = Db::open(&base.join("h38_01.db")).unwrap();
        db_h1.record_known_checkout(&parent_s, Some("ParentP")).unwrap();
        db_h1
            .insert_agent_message(&AgentMessage {
                id: "msg_h38_01_only".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: only_msg_child_s.clone(),
                subject: "Child-only mission".into(),
                body: "Must never route to ParentP".into(),
                thread_id: "thr_h38_01".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_old.clone(),
            })
            .unwrap();
        // Collapse `/P/OnlyMsgChild` BEFORE watchdog runs!
        std::fs::remove_dir_all(only_msg_child.join(".git")).unwrap();
        set_auto_wake_enabled(true);
        run_watchdog_patrol_once(&db_h1, &cfg, &engine, &tx).await;
        assert!(
            db_h1.list_spawned_sessions(10).unwrap().is_empty(),
            "H38-01: Watchdog MUST NOT route collapsed child message onto ancestor `/P`!"
        );
        // Direct SQLite transactional eligibility MUST ALSO reject `/P` session referencing `msg_h38_01_only`!
        let parent_ck = crate::config::canonical_repo_key(&parent_s);
        let bogus_parent_sess = SpawnedSession {
            id: "ses_h38_01_bogus".into(),
            target_provider: "codex".into(),
            requested_by: "claude".into(),
            model: None,
            repo_path: parent_s.clone(),
            project: "ParentP".into(),
            title: "Bogus parent dispatch".into(),
            prompt: "p".into(),
            mode: "antigravity_queue".into(),
            status: "queued".into(),
            external_session_id: None,
            output_summary: None,
            error: None,
            created_at: Utc::now().to_rfc3339(),
            started_at: None,
            finished_at: None,
            delivered_msg_ids: vec!["msg_h38_01_only".into()],
            delivery_trusted: true,
        };
        let bogus_notif = AgentMessage {
            id: "msg_h38_01_notif".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: parent_s.clone(),
            subject: "[Spawn ses_h38_01_bogus] Bogus".into(),
            body: "p".into(),
            thread_id: "ses_h38_01_bogus".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: Utc::now().to_rfc3339(),
        };
        assert!(
            !db_h1
                .insert_queued_session_with_notification_atomic(
                    &bogus_parent_sess,
                    &parent_ck,
                    false,
                    &bogus_notif,
                )
                .unwrap(),
            "H38-01: SQLite dispatch tx MUST reject mismatched target identity `/P` for `/P/C` message!"
        );
        // M38-04 single-snapshot mismatch inside dispatch tx: passing wrong `target_canon_key` errors!
        assert!(
            db_h1
                .insert_queued_session_with_notification_atomic(
                    &SpawnedSession {
                        id: "ses_m38_04_mismatch".into(),
                        delivered_msg_ids: vec![],
                        delivery_trusted: false,
                        ..bogus_parent_sess.clone()
                    },
                    "wrong/canon/key",
                    true,
                    &bogus_notif,
                )
                .is_err(),
            "M38-04: Dispatch tx MUST reject `target_canon_key` mismatch against single live snapshot!"
        );
        // H38-01 alias binding on retry: alias message bound on first delivery -> fails before
        // collection -> checkout collapses -> retry onto `/P` blocked!
        db_h1.record_known_checkout(&alias_retry_s, Some("AliasRetryOnly")).unwrap();
        db_h1
            .insert_agent_message(&AgentMessage {
                id: "msg_h38_01_alias".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: "AliasRetryOnly".into(),
                subject: "Alias mission".into(),
                body: "Bound to AliasRetryChild".into(),
                thread_id: "thr_h38_01_alias".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_old.clone(),
            })
            .unwrap();
        let alias_ck = crate::config::canonical_repo_key(&alias_retry_s);
        assert!(
            db_h1
                .insert_queued_session_with_notification_atomic(
                    &SpawnedSession {
                        id: "ses_h38_01_alias1".into(),
                        repo_path: alias_retry_s.clone(),
                        project: "AliasRetryOnly".into(),
                        delivered_msg_ids: vec!["msg_h38_01_alias".into()],
                        ..bogus_parent_sess.clone()
                    },
                    &alias_ck,
                    true,
                    &AgentMessage {
                        id: "msg_h38_01_anotif".into(),
                        thread_id: "ses_h38_01_alias1".into(),
                        subject: "[Spawn ses_h38_01_alias1] Alias".into(),
                        ..bogus_notif.clone()
                    },
                )
                .unwrap()
        );
        let _ = ack_spawned_session(
            &db_h1,
            &tx,
            "ses_h38_01_alias1",
            AckSpawnedSessionReq {
                status: "failed".into(),
                external_session_id: None,
                output_summary: None,
                error: Some("retryable pre-collection failure".into()),
                claim_token: None,
            },
        )
        .unwrap();
        std::fs::remove_dir_all(alias_retry_child.join(".git")).unwrap();
        assert!(
            !db_h1
                .insert_queued_session_with_notification_atomic(
                    &SpawnedSession {
                        id: "ses_h38_01_alias_wrong_parent".into(),
                        repo_path: parent_s.clone(),
                        project: "ParentP".into(),
                        delivered_msg_ids: vec!["msg_h38_01_alias".into()],
                        ..bogus_parent_sess.clone()
                    },
                    &parent_ck,
                    true,
                    &AgentMessage {
                        id: "msg_h38_01_anotif2".into(),
                        thread_id: "ses_h38_01_alias_wrong_parent".into(),
                        subject: "[Spawn ses_h38_01_alias_wrong_parent] Alias2".into(),
                        ..bogus_notif.clone()
                    },
                )
                .unwrap(),
            "H38-01: Bound alias message MUST refuse retry against a different checkout `/P`!"
        );

        // H38-02 + CL-L38-05: Status, recent, active, peek, and MasterRelayStatus MUST NEVER leak `claim_token`!
        let db_h2 = Db::open(&base.join("h38_02.db")).unwrap();
        let mut minted_tokens: Vec<String> = Vec::new();
        for i in 0..25 {
            let sid = format!("ses_h38_02_{i:02}");
            let ts = (Utc::now() - chrono::Duration::seconds(300 - i as i64)).to_rfc3339();
            db_h2
                .insert_spawned_session(&SpawnedSession {
                    id: sid,
                    target_provider: "gemini".into(),
                    requested_by: "codex".into(),
                    model: None,
                    repo_path: dedup_s.clone(),
                    project: "DedupRepo".into(),
                    title: format!("Job {i}"),
                    prompt: "p".into(),
                    mode: "antigravity_queue".into(),
                    status: "queued".into(),
                    external_session_id: None,
                    output_summary: None,
                    error: None,
                    created_at: ts,
                    started_at: None,
                    finished_at: None,
                    delivered_msg_ids: vec![],
                    delivery_trusted: false,
                })
                .unwrap();
        }
        let claimed_20 = list_validated_queued_dispatches(&db_h2, &tx, Some("gemini"), 20);
        assert_eq!(claimed_20.len(), 20);
        for c in &claimed_20 {
            assert_eq!(
                c.claim_token.len(),
                36,
                "CL-L38-05: Claim token MUST carry full 128-bit UUID entropy (`clm_` + 32 hex)!"
            );
            assert!(c.claim_token.starts_with("clm_"));
            minted_tokens.push(c.claim_token.clone());
        }
        let status_obj = get_status(&db_h2, &cfg);
        let status_json = serde_json::to_string(&status_obj).unwrap();
        let status_sessions_json = serde_json::to_string(&status_obj.recent_sessions).unwrap();
        let single_json = serde_json::to_string(&db_h2.get_spawned_session("ses_h38_02_00").unwrap()).unwrap();
        let recent_json = serde_json::to_string(&db_h2.list_spawned_sessions(25).unwrap()).unwrap();
        let active_json = serde_json::to_string(&db_h2.list_active_spawned_sessions().unwrap()).unwrap();
        let peek_json = serde_json::to_string(&db_h2.list_queued_dispatches_peek(Some("gemini"), 25).unwrap()).unwrap();
        for tok in &minted_tokens {
            assert!(!status_json.contains(tok), "H38-02: `get_status` leaked live token `{tok}`!");
        }
        for (label, blob) in [
            ("get_status.recent_sessions", &status_sessions_json),
            ("get_spawned_session", &single_json),
            ("list_spawned_sessions", &recent_json),
            ("list_active_spawned_sessions", &active_json),
            ("list_queued_dispatches_peek", &peek_json),
        ] {
            assert!(!blob.contains("claim_token"), "H38-02: `{label}` MUST NOT serialize `claim_token`!");
            for tok in &minted_tokens {
                assert!(!blob.contains(tok), "H38-02: `{label}` leaked live token `{tok}`!");
            }
        }
        // Peek MUST NOT claim the remaining 5 queued rows!
        let remaining_5 = list_validated_queued_dispatches(&db_h2, &tx, Some("gemini"), 20);
        assert_eq!(remaining_5.len(), 5, "Non-claiming peek MUST NOT consume queued dispatches!");

        // H38-03: Durable restart-proof delivery deduplication (`message_deliveries`)!
        let db_h3 = Db::open(&base.join("h38_03.db")).unwrap();
        let dedup_ck = crate::config::canonical_repo_key(&dedup_s);
        db_h3.record_known_checkout(&dedup_s, Some("DedupRepo")).unwrap();
        db_h3
            .insert_agent_message(&AgentMessage {
                id: "msg_h38_03_once".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: dedup_s.clone(),
                subject: "Deliver strictly once".into(),
                body: "Do not repeat after restart".into(),
                thread_id: "thr_h38_03".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_old.clone(),
            })
            .unwrap();
        run_watchdog_patrol_once(&db_h3, &cfg, &engine, &tx).await;
        let first_runs = db_h3.list_spawned_sessions(10).unwrap();
        assert_eq!(first_runs.len(), 1);
        let tok_h3 = claim_queued_session(&db_h3, &first_runs[0].id);
        let _ = ack_spawned_session(
            &db_h3,
            &tx,
            &first_runs[0].id,
            AckSpawnedSessionReq {
                status: "succeeded".into(),
                external_session_id: Some("conv_h3".into()),
                output_summary: Some("Done".into()),
                error: None,
                claim_token: Some(tok_h3),
            },
        )
        .unwrap();
        // Original mission intentionally STILL `unread`! Simulate daemon restart (wipe process state)!
        {
            let mut g = state().lock().unwrap();
            g.promoted_msg_ids.remove("msg_h38_03_once");
            g.last_wake_by_key.remove(&("codex".into(), dedup_ck.clone()));
        }
        run_watchdog_patrol_once(&db_h3, &cfg, &engine, &tx).await;
        assert_eq!(
            db_h3.list_spawned_sessions(10).unwrap().len(),
            1,
            "H38-03: Completed delivery MUST NOT be re-dispatched after daemon restart!"
        );
        assert!(
            !db_h3
                .insert_spawned_session_if_no_active_conflict(
                    &SpawnedSession {
                        id: "ses_h38_03_dup".into(),
                        repo_path: dedup_s.clone(),
                        project: "DedupRepo".into(),
                        delivered_msg_ids: vec!["msg_h38_03_once".into()],
                        delivery_trusted: true,
                        ..bogus_parent_sess.clone()
                    },
                    &dedup_ck,
                )
                .unwrap(),
            "H38-03: Second trusted session referencing completed mission MUST be rejected in SQLite!"
        );

        // H38-04: Historical child reply `/P/ReplyChild` MUST NOT ack parent `/P` task after child collapse!
        let db_h4 = Db::open(&base.join("h38_04.db")).unwrap();
        let t1 = (Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
        let t2 = (Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
        db_h4
            .insert_agent_message(&AgentMessage {
                id: "msg_h38_04_parent_task".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: parent_s.clone(),
                subject: "Valid parent task".into(),
                body: "Must NOT be acked by collapsed child reply".into(),
                thread_id: "thr_h38_04_p".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t1.clone(),
            })
            .unwrap();
        // Insert historical reply from `/P/ReplyChild` WHILE `/P/ReplyChild` is still an independent repo!
        db_h4
            .insert_agent_message(&AgentMessage {
                id: "msg_h38_04_child_reply".into(),
                from_provider: "codex".into(),
                to_provider: "claude".into(),
                project: reply_child_s.clone(),
                subject: "Child reply".into(),
                body: "Done in ReplyChild".into(),
                thread_id: "thr_h38_04_c".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: Some(crate::db::AgentMessageOutcome::Succeeded),
                status: "read".into(),
                created_at: t2.clone(),
            })
            .unwrap();
        // Also insert an active parent relay session to verify `complete_relay_session_on_verified_reply`!
        let parent_relay_sess = SpawnedSession {
            id: "ses_h38_04_parent_relay".into(),
            target_provider: "codex".into(),
            requested_by: "claude".into(),
            model: None,
            repo_path: parent_s.clone(),
            project: "ParentP".into(),
            title: "Parent relay".into(),
            prompt: "p".into(),
            mode: "antigravity_queue".into(),
            status: "running".into(),
            external_session_id: None,
            output_summary: None,
            error: None,
            created_at: t1.clone(),
            started_at: Some(t1.clone()),
            finished_at: None,
            delivered_msg_ids: vec!["msg_h38_04_parent_task".into()],
            delivery_trusted: true,
        };
        db_h4.insert_spawned_session(&parent_relay_sess).unwrap();
        // Collapse `/P/ReplyChild` so live filesystem now resolves `/P/ReplyChild` to `/P`!
        std::fs::remove_dir_all(reply_child.join(".git")).unwrap();
        assert_eq!(
            sweep_replied_peer_messages(&db_h4),
            0,
            "H38-04: Collapsed historical child reply MUST NOT ack valid parent task during sweep!"
        );
        assert_eq!(
            db_h4
                .ack_replied_peer_messages_for_thread_at(
                    "codex",
                    "claude",
                    &reply_child_s,
                    Some("ses_h38_04_parent_relay"),
                    Some(&t2),
                    Some("msg_h38_04_child_reply"),
                )
                .unwrap(),
            0,
            "H38-04: Session-qualified ack with collapsed child reply MUST return 0!"
        );
        assert!(
            !db_h4
                .complete_relay_session_on_verified_reply_with_checkout(
                    "codex",
                    "claude",
                    &reply_child_s,
                    Some("msg_h38_04_child_reply"),
                    None,
                    None,
                    None,
                    None,
                    false,
                    "ses_h38_04_parent_relay",
                    Some(crate::db::AgentMessageOutcome::Succeeded),
                    "Done",
                    &t2,
                )
                .unwrap(),
            "H38-04: Collapsed child reply MUST NOT complete parent relay session!"
        );
        assert_eq!(
            db_h4.get_spawned_session("ses_h38_04_parent_relay").unwrap().unwrap().status,
            "running"
        );

        // M38-01 + M38-03: Relay claim lifecycle (whitespace external_id, immutable ID on failed,
        // post-dispatch `failed` ownership, idempotent terminal retry, claim-vs-timeout, prompt order)!
        let prompt_str = build_antigravity_relay_prompt();
        assert!(
            prompt_str.contains("ANTES de abrir qualquer conversa externa")
                && prompt_str.contains("SOMENTE após HTTP 200 OK"),
            "M38-01: Relay prompt MUST require confirming POST /ack BEFORE opening a conversation!"
        );
        let db_m1 = Db::open(&base.join("m38_01.db")).unwrap();
        let old_70m = (Utc::now() - chrono::Duration::minutes(70)).to_rfc3339();
        db_m1
            .insert_spawned_session(&SpawnedSession {
                id: "ses_m38_01_life".into(),
                target_provider: "gemini".into(),
                requested_by: "codex".into(),
                model: None,
                repo_path: dedup_s.clone(),
                project: "DedupRepo".into(),
                title: "Lifecycle".into(),
                prompt: "p".into(),
                mode: "antigravity_queue".into(),
                status: "queued".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                created_at: old_70m.clone(),
                started_at: None,
                finished_at: None,
                delivered_msg_ids: vec![],
                delivery_trusted: false,
            })
            .unwrap();
        let tok_m1 = claim_queued_session(&db_m1, "ses_m38_01_life");
        // M38-03: Active unexpired 90s claim MUST protect >60m queued session from timeout expiry!
        assert!(
            db_m1.expire_stale_spawned_session_atomic("ses_m38_01_life", Utc::now()).unwrap().is_none(),
            "M38-03: Watchdog timeout MUST NOT expire a queued session holding an active unexpired claim!"
        );
        // Dispatch with established `conv_real`
        let disp = ack_spawned_session(
            &db_m1,
            &tx,
            "ses_m38_01_life",
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: Some("  conv_real  ".into()),
                output_summary: None,
                error: None,
                claim_token: Some(tok_m1.clone()),
            },
        )
        .unwrap();
        assert_eq!(disp.external_session_id.as_deref(), Some("conv_real"));
        // Whitespace-only `external_session_id` MUST NOT clear `conv_real`!
        let ws_retry = ack_spawned_session(
            &db_m1,
            &tx,
            "ses_m38_01_life",
            AckSpawnedSessionReq {
                status: "running".into(),
                external_session_id: Some("   \t ".into()),
                output_summary: None,
                error: None,
                claim_token: Some(tok_m1.clone()),
            },
        )
        .unwrap();
        assert_eq!(
            ws_retry.external_session_id.as_deref(),
            Some("conv_real"),
            "M38-01: Whitespace-only external_session_id MUST NOT clear established conv_real!"
        );
        // Failing with a DIFFERENT external_session_id MUST fail with ExternalSessionConflict!
        assert!(matches!(
            ack_spawned_session(
                &db_m1,
                &tx,
                "ses_m38_01_life",
                AckSpawnedSessionReq {
                    status: "failed".into(),
                    external_session_id: Some("conv_hijack".into()),
                    output_summary: None,
                    error: Some("err".into()),
                    claim_token: Some(tok_m1.clone()),
                },
            ),
            Err(crate::db::SessionTransitionError::ExternalSessionConflict { .. })
        ));
        // Failing post-dispatch with wrong/missing token MUST fail with ClaimConflict even long after 90s!
        assert!(matches!(
            ack_spawned_session(
                &db_m1,
                &tx,
                "ses_m38_01_life",
                AckSpawnedSessionReq {
                    status: "failed".into(),
                    external_session_id: None,
                    output_summary: None,
                    error: Some("err".into()),
                    claim_token: Some("clm_wrong_owner".into()),
                },
            ),
            Err(crate::db::SessionTransitionError::ClaimConflict { .. })
        ));
        // Owning collector completes -> exact idempotent retry succeeds, wrong token or flip rejected!
        let fin1 = ack_spawned_session(
            &db_m1,
            &tx,
            "ses_m38_01_life",
            AckSpawnedSessionReq {
                status: "succeeded".into(),
                external_session_id: Some("conv_real".into()),
                output_summary: Some("Done".into()),
                error: None,
                claim_token: Some(tok_m1.clone()),
            },
        )
        .unwrap();
        let fin2 = ack_spawned_session(
            &db_m1,
            &tx,
            "ses_m38_01_life",
            AckSpawnedSessionReq {
                status: "succeeded".into(),
                external_session_id: Some("conv_real".into()),
                output_summary: Some("Done".into()),
                error: None,
                claim_token: Some(tok_m1.clone()),
            },
        )
        .unwrap();
        assert_eq!(fin1.finished_at, fin2.finished_at, "M38-01: Idempotent terminal retry MUST succeed!");
        assert!(matches!(
            ack_spawned_session(
                &db_m1,
                &tx,
                "ses_m38_01_life",
                AckSpawnedSessionReq {
                    status: "failed".into(),
                    external_session_id: None,
                    output_summary: None,
                    error: Some("flip".into()),
                    claim_token: Some(tok_m1),
                },
            ),
            Err(crate::db::SessionTransitionError::IllegalTransition { .. })
        ));
        // M38-03 expiry AFTER 90s claim elapses cleanly expires a >60m queued row!
        db_m1
            .insert_spawned_session(&SpawnedSession {
                id: "ses_m38_03_exp".into(),
                target_provider: "gemini".into(),
                requested_by: "codex".into(),
                model: None,
                repo_path: dedup_s.clone(),
                project: "DedupRepo".into(),
                title: "Expire after claim".into(),
                prompt: "p".into(),
                mode: "antigravity_queue".into(),
                status: "queued".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                created_at: old_70m,
                started_at: None,
                finished_at: None,
                delivered_msg_ids: vec![],
                delivery_trusted: false,
            })
            .unwrap();
        let _tok_exp = claim_queued_session(&db_m1, "ses_m38_03_exp");
        assert!(db_m1.expire_stale_spawned_session_atomic("ses_m38_03_exp", Utc::now()).unwrap().is_none());
        let after_lease = Utc::now() + chrono::Duration::seconds(120);
        assert!(
            db_m1.expire_stale_spawned_session_atomic("ses_m38_03_exp", after_lease).unwrap().is_some(),
            "M38-03: Queued session >60m old MUST expire once its 90s claim lease elapses!"
        );

        // M38-02 + M38-06 + L38-02: Cycle 37 DB migration with (1) active legacy `dispatched_to_app`
        // row (`claim_token IS NULL`) AND (2) Cycle 37 contaminated standalone non-Git row (`had_own_git_root=1`)!
        let c37_mig_path = base.join("c37_mig.db");
        let legacy_mig_ck = crate::config::canonical_repo_key(&legacy_mig_s);
        let dedup_ck_mig = crate::config::canonical_repo_key(&dedup_s);
        {
            let raw = rusqlite::Connection::open(&c37_mig_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE spawned_sessions (
                    id TEXT PRIMARY KEY, target_provider TEXT NOT NULL, requested_by TEXT NOT NULL,
                    model TEXT, repo_path TEXT NOT NULL, project TEXT NOT NULL DEFAULT 'global',
                    title TEXT NOT NULL, prompt TEXT NOT NULL, mode TEXT NOT NULL DEFAULT 'cli_autonomous',
                    status TEXT NOT NULL DEFAULT 'queued', external_session_id TEXT, output_summary TEXT,
                    error TEXT, created_at TEXT NOT NULL, started_at TEXT, finished_at TEXT,
                    delivered_msg_ids TEXT NOT NULL DEFAULT '[]', delivery_trusted INTEGER NOT NULL DEFAULT 0,
                    state_updated_at TEXT, checkout_canon_key TEXT, checkout_requires_git INTEGER
                );
                CREATE TABLE known_checkouts (
                    raw_norm TEXT PRIMARY KEY, repo_path TEXT NOT NULL, display_name TEXT,
                    had_own_git_root INTEGER NOT NULL DEFAULT 0, checkout_canon_key TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );",
            )
            .unwrap();
            let now_s = Utc::now().to_rfc3339();
            // Active pre-Cycle 38 `dispatched_to_app` session (will have NULL `claim_token`!)
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, created_at, started_at, checkout_canon_key, checkout_requires_git)
                 VALUES ('ses_legacy_active', 'gemini', 'codex', ?1, 'DedupRepo', 'Legacy active', 'p', 'antigravity_queue', 'dispatched_to_app', ?2, ?2, ?3, 1)",
                rusqlite::params![dedup_s, now_s, dedup_ck_mig],
            ).unwrap();
            // Cycle 37 contaminated standalone non-Git directory (`had_own_git_root = 1` + `checkout_requires_git = NULL`)
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, created_at, checkout_canon_key, checkout_requires_git)
                 VALUES ('ses_c37_contam', 'codex', 'claude', ?1, 'LegacyContamNonGit', 'Contam', 'p', 'antigravity_queue', 'succeeded', ?2, ?3, NULL)",
                rusqlite::params![legacy_mig_s, now_s, legacy_mig_ck],
            ).unwrap();
            raw.execute(
                "INSERT INTO known_checkouts (raw_norm, repo_path, display_name, had_own_git_root, checkout_canon_key, updated_at)
                 VALUES (?1, ?2, 'LegacyContamNonGit', 1, ?1, ?3)",
                rusqlite::params![legacy_mig_ck, legacy_mig_s, now_s],
            ).unwrap();
        }
        for _ in 0..2 {
            let db_mig = Db::open(&c37_mig_path).unwrap();
            let rec = db_mig
                .list_known_checkouts()
                .unwrap()
                .into_iter()
                .find(|r| r.raw_norm == legacy_mig_ck)
                .expect("healed standalone non-Git row must exist");
            assert!(
                !rec.had_own_git_root,
                "M38-06: Previously contaminated Cycle 37 standalone non-Git row MUST heal to `had_own_git_root = 0`!"
            );
        }
        let db_mig = Db::open(&c37_mig_path).unwrap();
        // Reject arbitrary bogus token on legacy NULL-token row, accept controlled completion with `None`!
        assert!(matches!(
            ack_spawned_session(
                &db_mig,
                &tx,
                "ses_legacy_active",
                AckSpawnedSessionReq {
                    status: "succeeded".into(),
                    external_session_id: Some("conv_leg".into()),
                    output_summary: Some("Done".into()),
                    error: None,
                    claim_token: Some("clm_bogus".into()),
                },
            ),
            Err(crate::db::SessionTransitionError::ClaimConflict { .. })
        ));
        let leg_done = ack_spawned_session(
            &db_mig,
            &tx,
            "ses_legacy_active",
            AckSpawnedSessionReq {
                status: "succeeded".into(),
                external_session_id: Some("conv_leg".into()),
                output_summary: Some("Recovered cleanly".into()),
                error: None,
                claim_token: None,
            },
        )
        .unwrap();
        assert_eq!(leg_done.status, "succeeded", "M38-02: Active legacy Relay session MUST complete cleanly!");

        // M38-05: Deleting ordinary registered subdir `/P/src` MUST NOT invalidate healthy parent `/P`!
        let db_m5 = Db::open(&base.join("m38_05.db")).unwrap();
        db_m5.record_known_checkout(&parent_s, Some("ParentP")).unwrap();
        db_m5.record_known_checkout(&parent_src_s, None).unwrap();
        std::fs::remove_dir_all(&parent_src).unwrap();
        let mut idx_m5 = WatchdogRepoIndex::default();
        for rec in db_m5.list_known_checkouts().unwrap() {
            idx_m5.index_known_checkout(&rec);
        }
        assert_eq!(
            idx_m5.resolve(&parent_s).map(|(_, rp)| rp),
            Some(parent_s.clone()),
            "M38-05: Missing ordinary subdir `/P/src` MUST NOT invalidate healthy parent `/P`!"
        );
        assert_eq!(
            idx_m5.resolve("ParentP").map(|(_, rp)| rp),
            Some(parent_s.clone()),
            "M38-05: Alias `ParentP` MUST remain resolvable when only `/P/src` disappears!"
        );

        // M38-08: Indexed query plan (NO full-table SCAN!) + concurrent `'ack'` preserved during sweep!
        let db_m8 = Db::open(&base.join("m38_08.db")).unwrap();
        {
            let raw = rusqlite::Connection::open(base.join("m38_08.db")).unwrap();
            let mut stmt = raw
                .prepare(
                    "EXPLAIN QUERY PLAN
                     SELECT id, from_provider, to_provider, project, subject, thread_id,
                            session_outcome, created_at, checkout_canon_key, checkout_requires_git
                     FROM agent_messages
                     WHERE LOWER(from_provider) = 'codex'
                       AND LOWER(to_provider) = 'claude'
                       AND julianday(created_at) IS NOT NULL
                       AND julianday(created_at) >= julianday('2026-01-01T00:00:00Z')
                     ORDER BY created_at DESC, id DESC",
                )
                .unwrap();
            let plan: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .map(|x| x.unwrap())
                .collect();
            let plan_joined = plan.join(" | ");
            assert!(
                plan_joined.contains("idx_agent_msgs_lower_pair_created"),
                "M38-08: Sweep reply query MUST use indexed `idx_agent_msgs_lower_pair_created`, got: {plan_joined}"
            );
        }
        db_m8
            .insert_agent_message(&AgentMessage {
                id: "msg_m38_08_ack".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: dedup_s.clone(),
                subject: "Ack preserve".into(),
                body: "b".into(),
                thread_id: "thr_m8".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "ack".into(),
                created_at: t1.clone(),
            })
            .unwrap();
        db_m8
            .insert_agent_message(&AgentMessage {
                id: "msg_m38_08_reply".into(),
                from_provider: "codex".into(),
                to_provider: "claude".into(),
                project: dedup_s.clone(),
                subject: "Reply".into(),
                body: "done".into(),
                thread_id: "thr_m8".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t2.clone(),
            })
            .unwrap();
        assert!(
            !db_m8
                .ack_unread_message_for_reply_atomic("msg_m38_08_ack", "msg_m38_08_reply")
                .unwrap(),
            "M38-08: Atomic sweep update MUST NOT overwrite concurrent `'ack'` back to `'read'`!"
        );

        // L38-01: Legacy pre-Cycle 38 duplicate prefix retires AT MOST 1 earliest row (`LIMIT 1`)!
        let db_l38 = Db::open(&base.join("l38_01.db")).unwrap();
        db_l38
            .insert_spawned_session(&SpawnedSession {
                id: "ses_legacy_dup_pfx".into(),
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: dedup_s.clone(),
                project: "DedupRepo".into(),
                title: "Legacy".into(),
                prompt: "p".into(),
                mode: "antigravity_queue".into(),
                status: "queued".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                created_at: t1.clone(),
                started_at: None,
                finished_at: None,
                delivered_msg_ids: vec![],
                delivery_trusted: false,
            })
            .unwrap();
        for (mid, ts) in [("msg_leg_pfx_1", &t1), ("msg_leg_pfx_2", &t2)] {
            db_l38
                .insert_agent_message(&AgentMessage {
                    id: mid.into(),
                    from_provider: "claude".into(),
                    to_provider: "codex".into(),
                    project: dedup_s.clone(),
                    subject: "[Spawn ses_legacy_dup_pfx] Duplicate prefix".into(),
                    body: "b".into(),
                    thread_id: "ses_legacy_dup_pfx".into(),
                    kind: crate::db::AgentMessageKind::Note,
                    session_outcome: None,
                    status: "unread".into(),
                    created_at: ts.clone(),
                })
                .unwrap();
        }
        let _ = ack_spawned_session(
            &db_l38,
            &tx,
            "ses_legacy_dup_pfx",
            AckSpawnedSessionReq {
                status: "failed".into(),
                external_session_id: None,
                output_summary: None,
                error: Some("revoked".into()),
                claim_token: None,
            },
        )
        .unwrap();
        let rem_l38: Vec<String> = db_l38
            .list_agent_messages(Some("codex"), true, 20)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(
            rem_l38,
            vec!["msg_leg_pfx_2".to_string()],
            "L38-01: Legacy fallback MUST retire AT MOST 1 earliest row (`LIMIT 1`)!"
        );

        // L38-02 (1) + L39-03: TRUE CONCURRENT OVERLAPPING COLLECTORS across 4 pre-opened SQLite
        // connections (opening before entering barrier avoids barrier deadlocks on panic)!
        let conc_path = base.join("l38_concurrent_collectors.db");
        let db_conc = Db::open(&conc_path).unwrap();
        for i in 0..6 {
            db_conc
                .insert_spawned_session(&SpawnedSession {
                    id: format!("ses_conc_{i}"),
                    target_provider: "gemini".into(),
                    requested_by: "codex".into(),
                    model: None,
                    repo_path: conc_s.clone(),
                    project: "ConcurrentRepo".into(),
                    title: format!("Conc {i}"),
                    prompt: "p".into(),
                    mode: "antigravity_queue".into(),
                    status: "queued".into(),
                    external_session_id: None,
                    output_summary: None,
                    error: None,
                    created_at: (Utc::now() - chrono::Duration::seconds(60 - i as i64)).to_rfc3339(),
                    started_at: None,
                    finished_at: None,
                    delivered_msg_ids: vec![],
                    delivery_trusted: false,
                })
                .unwrap();
        }
        let worker_dbs: Vec<Db> = (0..4).map(|_| Db::open(&conc_path).unwrap()).collect();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let mut all_claimed: Vec<String> = Vec::new();
        std::thread::scope(|s| {
            let mut handles = Vec::new();
            for db_t in worker_dbs {
                let b = barrier.clone();
                let tx_c = tx.clone();
                handles.push(s.spawn(move || {
                    b.wait();
                    list_validated_queued_dispatches(&db_t, &tx_c, Some("gemini"), 6)
                        .into_iter()
                        .map(|c| c.session.id)
                        .collect::<Vec<String>>()
                }));
            }
            for h in handles {
                all_claimed.extend(h.join().unwrap());
            }
        });
        let unique_claimed: HashSet<String> = all_claimed.iter().cloned().collect();
        assert_eq!(
            all_claimed.len(),
            6,
            "L38-02: Overlapping concurrent SQLite collectors MUST claim each session strictly ONCE (got {all_claimed:?})!"
        );
        assert_eq!(unique_claimed.len(), 6);

        // L38-02 (2) + L39-03: ACTUAL selection-to-insertion unread race using `PatrolReservePause`
        // with bounded `tokio::time::timeout` guards so regressions fail cleanly instead of hanging!
        let db_race = Db::open(&base.join("l38_race.db")).unwrap();
        db_race.record_known_checkout(&race_s, Some("RaceRepo")).unwrap();
        db_race
            .insert_agent_message(&AgentMessage {
                id: "msg_l38_race_unread".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: race_s.clone(),
                subject: "Race task".into(),
                body: "Read concurrently before insert".into(),
                thread_id: "thr_l38_race".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_old.clone(),
            })
            .unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let db_r1 = db_race.clone();
        let cfg_r1 = cfg.clone();
        let eng_r1 = engine.clone();
        let tx_r1 = tx.clone();
        let entered_c = entered.clone();
        let release_c = release.clone();
        let patrol_task = tokio::spawn(async move {
            run_watchdog_patrol_with_pause(
                &db_r1,
                &cfg_r1,
                &eng_r1,
                &tx_r1,
                Some(PatrolReservePause {
                    entered: entered_c,
                    release: release_c,
                }),
            )
            .await;
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("L39-03: PatrolReservePause must be entered within 5s");
        // Message becomes `'read'` AFTER watchdog selected & reserved it, BEFORE SQLite insert!
        assert!(db_race.mark_agent_message_status("msg_l38_race_unread", "read").unwrap());
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), patrol_task)
            .await
            .expect("L39-03: Patrol task must complete within 5s")
            .unwrap();
        assert!(
            db_race.list_spawned_sessions(10).unwrap().is_empty(),
            "L38-02: Selection-to-insertion unread race MUST abort cleanly with 0 spawned sessions!"
        );

        // L38-02 (3) + L39-03 + L40-03: Missing-key cooldown e2e regression on a REAL collapsed child
        // of `ParentP` with NON-EMPTY `delivered_msg_ids` so `restore_uncollected_delivery_eligibility`
        // executes the empty-key guard without touching healthy `ParentP` cooldown!
        let collapsed_nk_child = parent_p.join("CollapsedNullKeyChild");
        std::fs::create_dir_all(&collapsed_nk_child).unwrap();
        init_mock_git_repo(&collapsed_nk_child);
        let collapsed_nk_s = collapsed_nk_child.to_string_lossy().to_string();
        let healthy_parent_wk = ("codex".to_string(), parent_ck.clone());
        {
            let mut g = state().lock().unwrap();
            g.last_wake_by_key.insert(healthy_parent_wk.clone(), Instant::now());
            g.promoted_msg_ids.insert("msg_null_ck_revoked".into());
        }
        let db_nk = Db::open(&base.join("l38_null_key.db")).unwrap();
        db_nk
            .insert_spawned_session(&SpawnedSession {
                id: "ses_null_ck_e2e".into(),
                target_provider: "codex".into(),
                requested_by: "claude".into(),
                model: None,
                repo_path: collapsed_nk_s,
                project: "CollapsedNullKeyChild".into(),
                title: "Null ck".into(),
                prompt: "p".into(),
                mode: "antigravity_queue".into(),
                status: "queued".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                created_at: t1.clone(),
                started_at: None,
                finished_at: None,
                delivered_msg_ids: vec!["msg_null_ck_revoked".into()],
                delivery_trusted: true,
            })
            .unwrap();
        // Strip child's `.git` so it collapses into `ParentP` AND null out `checkout_canon_key`!
        std::fs::remove_dir_all(collapsed_nk_child.join(".git")).unwrap();
        {
            let raw = rusqlite::Connection::open(base.join("l38_null_key.db")).unwrap();
            raw.execute(
                "UPDATE spawned_sessions SET checkout_canon_key = NULL WHERE id = 'ses_null_ck_e2e'",
                [],
            )
            .unwrap();
        }
        assert!(list_validated_queued_dispatches(&db_nk, &tx, Some("codex"), 10).is_empty());
        {
            let g = state().lock().unwrap();
            assert!(
                !g.promoted_msg_ids.contains("msg_null_ck_revoked"),
                "L39-03: Non-empty revoked message ID MUST be cleared from promoted_msg_ids!"
            );
            assert!(
                g.last_wake_by_key.contains_key(&healthy_parent_wk),
                "L38-02 + L39-03 + L40-03: Missing-key invalidation on collapsed child of ParentP MUST NOT clear cooldown on healthy ParentP!"
            );
        }

        // Section 4 Queue Ordering Edge Cases: Mixed RFC3339 timezone offsets + malformed `claim_expires_at`!
        let db_tz = Db::open(&base.join("l38_tz_fifo.db")).unwrap();
        db_tz
            .insert_spawned_session(&SpawnedSession {
                id: "ses_tz_later_utc".into(),
                target_provider: "gemini".into(),
                requested_by: "codex".into(),
                model: None,
                repo_path: dedup_s.clone(),
                project: "DedupRepo".into(),
                title: "09:00Z".into(),
                prompt: "p".into(),
                mode: "antigravity_queue".into(),
                status: "queued".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                created_at: "2026-12-18T09:00:00Z".into(),
                started_at: None,
                finished_at: None,
                delivered_msg_ids: vec![],
                delivery_trusted: false,
            })
            .unwrap();
        db_tz
            .insert_spawned_session(&SpawnedSession {
                id: "ses_tz_earlier_plus2".into(),
                target_provider: "gemini".into(),
                requested_by: "codex".into(),
                model: None,
                repo_path: dedup_s.clone(),
                project: "DedupRepo".into(),
                title: "10:00+02:00 (08:00Z)".into(),
                prompt: "p".into(),
                mode: "antigravity_queue".into(),
                status: "queued".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                created_at: "2026-12-18T10:00:00+02:00".into(),
                started_at: None,
                finished_at: None,
                delivered_msg_ids: vec![],
                delivery_trusted: false,
            })
            .unwrap();
        {
            let raw = rusqlite::Connection::open(base.join("l38_tz_fifo.db")).unwrap();
            raw.execute(
                "UPDATE spawned_sessions SET claim_token = 'clm_corrupt', claim_expires_at = 'not-a-timestamp' WHERE id = 'ses_tz_earlier_plus2'",
                [],
            )
            .unwrap();
        }
        let tz_first = list_validated_queued_dispatches(&db_tz, &tx, Some("gemini"), 1);
        assert_eq!(tz_first.len(), 1);
        assert_eq!(
            tz_first[0].session.id, "ses_tz_earlier_plus2",
            "Mixed RFC3339 offsets (`10:00+02:00` == `08:00Z`) & malformed `claim_expires_at` MUST recover and sort chronologically before `09:00Z`!"
        );

        drop(db_h1);
        drop(db_h2);
        drop(db_h3);
        drop(db_h4);
        drop(db_m1);
        drop(db_mig);
        drop(db_m5);
        drop(db_m8);
        drop(db_l38);
        drop(db_conc);
        drop(db_race);
        drop(db_nk);
        drop(db_tz);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Cycle 40 comprehensive hardening suite covering ALL 6 Codex Minimum Acceptance Gates +
    /// H39-01..04 + M39-01..08 + L39-01..03 + CL-L39-01..06!
    #[tokio::test]
    async fn cycle40_h39_01_04_m39_01_08_l39_01_03_hardening_suite() {
        let base = std::env::temp_dir().join(format!(
            "eq_c40_{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        let parent_p = base.join("ParentP");
        let damaged_child = parent_p.join("DamagedChild");
        let work_repo = base.join("WorkRepo");
        let restart_repo = base.join("RestartRepo");
        let alias_repo = base.join("AliasRepo");
        let ref_bad_repo = base.join("RefBadRepo");
        let ref_slash_repo = base.join("RefSlashRepo");
        let ref_multi_repo = base.join("RefMultiRepo");
        let wt_conflict_repo = base.join("WtConflictRepo");
        let genuine_hist_repo = base.join("GenuineHistRepo");
        let reply_toctou_parent = base.join("ReplyToctouParent");
        let reply_toctou_child = reply_toctou_parent.join("Child");

        for dir in [
            &parent_p,
            &damaged_child,
            &work_repo,
            &restart_repo,
            &alias_repo,
            &ref_bad_repo,
            &ref_slash_repo,
            &ref_multi_repo,
            &wt_conflict_repo,
            &genuine_hist_repo,
            &reply_toctou_parent,
            &reply_toctou_child,
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        // Healthy independent Git repos
        for dir in [
            &parent_p,
            &work_repo,
            &restart_repo,
            &alias_repo,
            &genuine_hist_repo,
            &reply_toctou_parent,
            &reply_toctou_child,
        ] {
            let gd = dir.join(".git");
            std::fs::create_dir_all(gd.join("objects")).unwrap();
            std::fs::create_dir_all(gd.join("refs")).unwrap();
            std::fs::write(gd.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        }
        // Gate 3 (`H39-03`): Damaged `.git` in `DamagedChild` (missing objects/refs + bogus HEAD)
        std::fs::create_dir_all(damaged_child.join(".git")).unwrap();
        std::fs::write(damaged_child.join(".git").join("HEAD"), "garbage\n").unwrap();

        // M39-04: Malformed ref-format / multi-line HEAD / conflicting core.worktree repos
        for (repo, head_body) in [
            (&ref_bad_repo, "ref: refs/heads/bad.lock\n"),
            (&ref_slash_repo, "ref: refs/heads//main\n"),
            (&ref_multi_repo, "ref: refs/heads/main\nextra-line\n"),
        ] {
            let gd = repo.join(".git");
            std::fs::create_dir_all(gd.join("objects")).unwrap();
            std::fs::create_dir_all(gd.join("refs")).unwrap();
            std::fs::write(gd.join("HEAD"), head_body).unwrap();
        }
        {
            let gd = wt_conflict_repo.join(".git");
            std::fs::create_dir_all(gd.join("objects")).unwrap();
            std::fs::create_dir_all(gd.join("refs")).unwrap();
            std::fs::write(gd.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::write(
                gd.join("config"),
                "[core]\n\tworktree = /one\n\tworktree = /two\n",
            )
            .unwrap();
        }

        let parent_s = parent_p.to_string_lossy().to_string();
        let damaged_s = damaged_child.to_string_lossy().to_string();
        let work_s = work_repo.to_string_lossy().to_string();
        let restart_s = restart_repo.to_string_lossy().to_string();
        let alias_s = alias_repo.to_string_lossy().to_string();
        let genuine_hist_s = genuine_hist_repo.to_string_lossy().to_string();
        let toctou_child_s = reply_toctou_child.to_string_lossy().to_string();

        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _rx) = broadcast::channel::<String>(64);
        let t_old = (Utc::now() - chrono::Duration::minutes(12)).to_rfc3339();
        let t_now = Utc::now().to_rfc3339();
        let _ = set_auto_wake_enabled(true);

        // =====================================================================
        // GATE 1 (`H39-01`): Transactional migration + concurrent `Db::open()` vs
        // revocation/orphan `message_deliveries` auto-repair!
        // =====================================================================
        let gate1_path = base.join("gate1_mig.db");
        {
            let db_seed = Db::open(&gate1_path).unwrap();
            db_seed.record_known_checkout(&work_s, Some("WorkRepo")).unwrap();
            db_seed
                .insert_agent_message(&AgentMessage {
                    id: "msg_g1_orphan".into(),
                    from_provider: "claude".into(),
                    to_provider: "codex".into(),
                    project: work_s.clone(),
                    subject: "Orphan delivery".into(),
                    body: "Should heal on migration".into(),
                    thread_id: "thr_g1".into(),
                    kind: crate::db::AgentMessageKind::Note,
                    session_outcome: None,
                    status: "unread".into(),
                    created_at: t_old.clone(),
                })
                .unwrap();
            db_seed
                .insert_spawned_session(&SpawnedSession {
                    id: "ses_g1_revoked".into(),
                    target_provider: "codex".into(),
                    requested_by: "claude".into(),
                    model: None,
                    repo_path: work_s.clone(),
                    project: "WorkRepo".into(),
                    title: "Revoked before open".into(),
                    prompt: "p".into(),
                    mode: "antigravity_queue".into(),
                    status: "queued".into(),
                    external_session_id: None,
                    output_summary: None,
                    error: None,
                    created_at: t_old.clone(),
                    started_at: None,
                    finished_at: None,
                    delivered_msg_ids: vec!["msg_g1_orphan".into()],
                    delivery_trusted: true,
                })
                .unwrap();
            // Inject stale/inconsistent `message_deliveries` row for a failed untrusted session
            let raw = rusqlite::Connection::open(&gate1_path).unwrap();
            raw.execute(
                "UPDATE spawned_sessions SET status = 'failed', delivery_trusted = 0, delivered_msg_ids = '[]' WHERE id = 'ses_g1_revoked'",
                [],
            )
            .unwrap();
            raw.execute(
                "INSERT OR REPLACE INTO message_deliveries (msg_id, session_id, status, updated_at)
                 VALUES ('msg_g1_orphan', 'ses_g1_revoked', 'active', ?1)",
                rusqlite::params![t_now],
            )
            .unwrap();
        }
        // Concurrently open 4 DB handles racing migration/repair inside `BEGIN IMMEDIATE`!
        let barrier_g1 = std::sync::Arc::new(std::sync::Barrier::new(4));
        std::thread::scope(|s| {
            let mut hs = Vec::new();
            for _ in 0..4 {
                let p = gate1_path.clone();
                let b = barrier_g1.clone();
                hs.push(s.spawn(move || {
                    b.wait();
                    let _db = Db::open(&p).expect("H39-01: Concurrent transactional Db::open MUST NOT error!");
                }));
            }
            for h in hs {
                h.join().unwrap();
            }
        });
        {
            let raw = rusqlite::Connection::open(&gate1_path).unwrap();
            let remaining: i64 = raw
                .query_row(
                    "SELECT COUNT(*) FROM message_deliveries WHERE msg_id = 'msg_g1_orphan'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                remaining, 0,
                "Gate 1 (H39-01): Orphaned/stale `message_deliveries` row from revoked session MUST be cleaned atomically!"
            );
        }

        // =====================================================================
        // GATE 2 (`H39-02` + `CL-L39-03`): Pre-opening `dispatched_to_app -> failed`
        // releases `message_deliveries` for auto-retry; 45m timeout without ext_id
        // marks `'uncertain_timeout'` and `rearm_message_delivery` explicitly re-arms it!
        // =====================================================================
        let db_g2 = Db::open(&base.join("gate2.db")).unwrap();
        db_g2.record_known_checkout(&work_s, Some("WorkRepo")).unwrap();
        db_g2
            .insert_agent_message(&AgentMessage {
                id: "msg_g2_preopen".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: work_s.clone(),
                subject: "Pre-opening failure retry".into(),
                body: "Needs retry".into(),
                thread_id: "thr_g2_pre".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_old.clone(),
            })
            .unwrap();
        run_watchdog_patrol_once(&db_g2, &cfg, &engine, &tx).await;
        let g2_s1 = db_g2.list_spawned_sessions(10).unwrap();
        assert_eq!(g2_s1.len(), 1);
        let tok_g2 = claim_queued_session(&db_g2, &g2_s1[0].id);
        // Step 1: Confirm `dispatched_to_app` BEFORE opening external conversation (`external_session_id = None`)
        let _ = ack_spawned_session(
            &db_g2,
            &tx,
            &g2_s1[0].id,
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                claim_token: Some(tok_g2.clone()),
            },
        )
        .unwrap();
        // Step 2: Conversation creation fails -> collector reports `failed` without `external_session_id`
        let failed_pre = ack_spawned_session(
            &db_g2,
            &tx,
            &g2_s1[0].id,
            AckSpawnedSessionReq {
                status: "failed".into(),
                external_session_id: None,
                output_summary: None,
                error: Some("Failed before opening external session".into()),
                claim_token: Some(tok_g2),
            },
        )
        .unwrap();
        assert!(!failed_pre.delivery_trusted && failed_pre.delivered_msg_ids.is_empty());
        // Watchdog MUST cleanly retry `msg_g2_preopen` into a fresh session!
        run_watchdog_patrol_once(&db_g2, &cfg, &engine, &tx).await;
        let g2_s2 = db_g2.list_spawned_sessions(10).unwrap();
        assert_eq!(
            g2_s2.len(),
            2,
            "Gate 2 (H39-02): Pre-opening `dispatched_to_app (ext_id=None) -> failed` MUST release delivery for retry!"
        );
        // Now test 45m timeout on `dispatched_to_app` without `external_session_id` -> `'uncertain_timeout'` + explicit rearm!
        let g2_newest = g2_s2.iter().find(|s| s.status == "queued").unwrap();
        let tok_g2_2 = claim_queued_session(&db_g2, &g2_newest.id);
        let _ = ack_spawned_session(
            &db_g2,
            &tx,
            &g2_newest.id,
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                claim_token: Some(tok_g2_2),
            },
        )
        .unwrap();
        // Cannot re-arm while `'active'`!
        assert!(
            !rearm_message_delivery_and_clear_watchdog(&db_g2, &tx, "msg_g2_preopen").unwrap(),
            "CL-L39-03: Must NOT re-arm an `'active'` message delivery!"
        );
        let after_50m = Utc::now() + chrono::Duration::minutes(50);
        assert!(
            db_g2
                .expire_stale_spawned_session_atomic(&g2_newest.id, after_50m)
                .unwrap()
                .is_some()
        );
        // Should stay blocked from blind duplicate auto-dispatch (`'uncertain_timeout'`) until explicitly rearmed!
        run_watchdog_patrol_once(&db_g2, &cfg, &engine, &tx).await;
        assert_eq!(
            db_g2.list_spawned_sessions(10).unwrap().len(),
            2,
            "Gate 2 (H39-02): `'uncertain_timeout'` MUST block blind duplicate auto-retry!"
        );
        // H40-01: Production rearm clears BOTH SQLite delivery AND live Watchdog state with ZERO manual state wipes!
        assert!(
            rearm_message_delivery_and_clear_watchdog(&db_g2, &tx, "msg_g2_preopen").unwrap(),
            "Gate 2 (H39-02 + H40-01 + CL-L39-03): Explicit production rearm MUST clear `'uncertain_timeout'` & Watchdog memory!"
        );
        run_watchdog_patrol_once(&db_g2, &cfg, &engine, &tx).await;
        assert_eq!(
            db_g2.list_spawned_sessions(10).unwrap().len(),
            3,
            "Gate 2 (H39-02 + H40-01): Rearmed message MUST dispatch immediately without manual state clearing!"
        );

        // =====================================================================
        // GATE 3 (`H39-03`): Damaged `/P/DamagedChild/.git` at ingestion -> delete
        // `.git` -> Watchdog, dispatch tx, sweep & immediate ack ALL refuse `/P`!
        // =====================================================================
        let db_g3 = Db::open(&base.join("gate3.db")).unwrap();
        db_g3.record_known_checkout(&parent_s, Some("ParentP")).unwrap();
        db_g3
            .insert_agent_message(&AgentMessage {
                id: "msg_g3_damaged_task".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: damaged_s.clone(),
                subject: "Damaged checkout task".into(),
                body: "Must NEVER fall back to ParentP".into(),
                thread_id: "thr_g3".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_old.clone(),
            })
            .unwrap();
        // Also insert a healthy parent task + a damaged child reply to test reply-side poisoning!
        db_g3
            .insert_agent_message(&AgentMessage {
                id: "msg_g3_parent_valid".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: parent_s.clone(),
                subject: "Valid ParentP task".into(),
                body: "Must stay unread".into(),
                thread_id: "thr_g3_parent".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_old.clone(),
            })
            .unwrap();
        db_g3
            .insert_agent_message(&AgentMessage {
                id: "msg_g3_damaged_reply".into(),
                from_provider: "codex".into(),
                to_provider: "claude".into(),
                project: damaged_s.clone(),
                subject: "Damaged child reply".into(),
                body: "Must NEVER ack ParentP after .git deletion".into(),
                thread_id: "thr_g3_reply".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_now.clone(),
            })
            .unwrap();
        // Now delete `DamagedChild/.git` so `DamagedChild` looks like a clean subdirectory of `ParentP`!
        std::fs::remove_dir_all(damaged_child.join(".git")).unwrap();
        // 1) Sweep MUST NOT ack `msg_g3_parent_valid` using `msg_g3_damaged_reply`!
        assert_eq!(
            sweep_replied_peer_messages(&db_g3),
            0,
            "Gate 3 (H39-03): Sweep MUST refuse `'unresolved_invalid'` child reply even after `.git` deletion!"
        );
        // 2) Immediate ack using `msg_g3_damaged_reply` MUST return 0!
        assert_eq!(
            db_g3
                .ack_replied_peer_messages_for_thread_at(
                    "codex",
                    "claude",
                    &damaged_s,
                    Some("thr_g3_reply"),
                    Some(&t_now),
                    Some("msg_g3_damaged_reply"),
                )
                .unwrap(),
            0,
            "Gate 3 (H39-03): Immediate ack MUST refuse `'unresolved_invalid'` reply!"
        );
        // 3) Dispatch tx attempting to deliver `msg_g3_damaged_task` into `ParentP` MUST reject!
        let parent_ck = crate::config::canonical_repo_key(&parent_s);
        assert!(
            !db_g3
                .insert_queued_session_with_notification_atomic(
                    &SpawnedSession {
                        id: "ses_g3_bad_disp".into(),
                        target_provider: "codex".into(),
                        requested_by: "claude".into(),
                        model: None,
                        repo_path: parent_s.clone(),
                        project: "ParentP".into(),
                        title: "Bad dispatch".into(),
                        prompt: "p".into(),
                        mode: "antigravity_queue".into(),
                        status: "queued".into(),
                        external_session_id: None,
                        output_summary: None,
                        error: None,
                        created_at: t_now.clone(),
                        started_at: None,
                        finished_at: None,
                        delivered_msg_ids: vec!["msg_g3_damaged_task".into()],
                        delivery_trusted: true,
                    },
                    &parent_ck,
                    true,
                    &AgentMessage {
                        id: "msg_g3_notif".into(),
                        from_provider: "claude".into(),
                        to_provider: "codex".into(),
                        project: parent_s.clone(),
                        subject: "[Spawn ses_g3_bad_disp] Bad".into(),
                        body: "b".into(),
                        thread_id: "ses_g3_bad_disp".into(),
                        kind: crate::db::AgentMessageKind::Note,
                        session_outcome: None,
                        status: "unread".into(),
                        created_at: t_now.clone(),
                    },
                )
                .unwrap(),
            "Gate 3 (H39-03): Dispatch tx MUST refuse `'unresolved_invalid'` message!"
        );
        // 4) Watchdog patrol MUST NOT deliver `msg_g3_damaged_task` (only `msg_g3_parent_valid` is valid!)
        run_watchdog_patrol_once(&db_g3, &cfg, &engine, &tx).await;
        for s in db_g3.list_spawned_sessions(10).unwrap() {
            assert!(
                !s.delivered_msg_ids.iter().any(|id| id == "msg_g3_damaged_task"),
                "Gate 3 (H39-03): Watchdog MUST NEVER deliver `'unresolved_invalid'` message onto ParentP!"
            );
        }

        // =====================================================================
        // GATE 4 (`H39-04`): Uncollected `queued` session rejects terminal inbox
        // completion; claimed `running` session rejects without token, completes
        // WITH valid `session_claim_token`, AND preserves `claim_token` for
        // collector idempotent terminal `POST /ack`!
        // =====================================================================
        let db_g4 = Db::open(&base.join("gate4.db")).unwrap();
        let g4_sess = spawn_provider_session(
            db_g4.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "gemini".into(),
                requested_by: "codex".into(),
                model: None,
                repo_path: work_s.clone(),
                project: None,
                title: "Gate 4 Auth".into(),
                prompt: "Work".into(),
                keep_listening: false,
                allow_parallel: true,
            },
        )
        .await
        .unwrap();
        // (a) Uncollected `queued` session MUST reject terminal inbox report (even if sent!)
        let _ = orchestrator::send_agent_message(
            &db_g4,
            &tx,
            SendAgentMsgReq {
                from_provider: "gemini".into(),
                to_provider: "codex".into(),
                project: Some(work_s.clone()),
                subject: "Premature queued completion".into(),
                body: "Should fail".into(),
                thread_id: Some(g4_sess.id.clone()),
                kind: None,
                session_outcome: Some(crate::db::AgentMessageOutcome::Succeeded),
                session_claim_token: None,
            },
        )
        .unwrap();
        assert_eq!(
            db_g4.get_spawned_session(&g4_sess.id).unwrap().unwrap().status,
            "queued",
            "Gate 4 (H39-04): Uncollected `queued` session MUST NOT complete via inbox!"
        );
        // (b) Claim + transition to `running`
        let tok_g4 = claim_queued_session(&db_g4, &g4_sess.id);
        let _ = ack_spawned_session(
            &db_g4,
            &tx,
            &g4_sess.id,
            AckSpawnedSessionReq {
                status: "running".into(),
                external_session_id: Some("conv_g4".into()),
                output_summary: None,
                error: None,
                claim_token: Some(tok_g4.clone()),
            },
        )
        .unwrap();
        // (c) Terminal inbox report WITHOUT `session_claim_token` (or wrong token) MUST NOT complete!
        for bad_tok in [None, Some("clm_wrong_token".to_string())] {
            let _ = orchestrator::send_agent_message(
                &db_g4,
                &tx,
                SendAgentMsgReq {
                    from_provider: "gemini".into(),
                    to_provider: "codex".into(),
                    project: Some(work_s.clone()),
                    subject: "Unauthenticated terminal report".into(),
                    body: "Should be ignored".into(),
                    thread_id: Some(g4_sess.id.clone()),
                    kind: None,
                    session_outcome: Some(crate::db::AgentMessageOutcome::Succeeded),
                    session_claim_token: bad_tok,
                },
            )
            .unwrap();
            assert_eq!(
                db_g4.get_spawned_session(&g4_sess.id).unwrap().unwrap().status,
                "running",
                "Gate 4 (H39-04): Unauthenticated terminal inbox report MUST NOT complete claimed session!"
            );
        }
        // (d) Terminal inbox report WITH valid `session_claim_token` completes cleanly!
        let _ = orchestrator::send_agent_message(
            &db_g4,
            &tx,
            SendAgentMsgReq {
                from_provider: "gemini".into(),
                to_provider: "codex".into(),
                project: Some(work_s.clone()),
                subject: "Authenticated completion".into(),
                body: "All done".into(),
                thread_id: Some(g4_sess.id.clone()),
                kind: None,
                session_outcome: Some(crate::db::AgentMessageOutcome::Succeeded),
                session_claim_token: Some(tok_g4.clone()),
            },
        )
        .unwrap();
        assert_eq!(
            db_g4.get_spawned_session(&g4_sess.id).unwrap().unwrap().status,
            "succeeded",
            "Gate 4 (H39-04): Verified `session_claim_token` MUST complete active Relay session!"
        );
        // (e) Owning collector's subsequent idempotent terminal `POST /ack` MUST STILL SUCCEED!
        let idem_g4 = ack_spawned_session(
            &db_g4,
            &tx,
            &g4_sess.id,
            AckSpawnedSessionReq {
                status: "succeeded".into(),
                external_session_id: Some("conv_g4".into()),
                output_summary: Some("Done".into()),
                error: None,
                claim_token: Some(tok_g4),
            },
        )
        .expect("Gate 4 (H39-04): Retained `claim_token` MUST allow collector idempotent terminal POST /ack!");
        assert_eq!(idem_g4.status, "succeeded");

        // =====================================================================
        // GATE 5 (`H38-03` + `L39-03`): Genuine DB close + `Db::open()` restart
        // deduplication (completed stays deduped; pre-collection revoked retries)!
        // =====================================================================
        let gate5_path = base.join("gate5_restart.db");
        {
            let db5 = Db::open(&gate5_path).unwrap();
            db5.record_known_checkout(&restart_s, Some("RestartRepo")).unwrap();
            db5.insert_agent_message(&AgentMessage {
                id: "msg_g5_done".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: restart_s.clone(),
                subject: "Completed before restart".into(),
                body: "Do not re-dispatch".into(),
                thread_id: "thr_g5_1".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_old.clone(),
            })
            .unwrap();
            run_watchdog_patrol_once(&db5, &cfg, &engine, &tx).await;
            let s1 = db5.list_spawned_sessions(10).unwrap();
            assert_eq!(s1.len(), 1);
            let tok5 = claim_queued_session(&db5, &s1[0].id);
            let _ = ack_spawned_session(
                &db5,
                &tx,
                &s1[0].id,
                AckSpawnedSessionReq {
                    status: "succeeded".into(),
                    external_session_id: Some("conv_g5".into()),
                    output_summary: Some("OK".into()),
                    error: None,
                    claim_token: Some(tok5),
                },
            )
            .unwrap();
            // Now add a second message that gets pre-collection failed BEFORE restart!
            db5.insert_agent_message(&AgentMessage {
                id: "msg_g5_revoked".into(),
                from_provider: "claude".into(),
                to_provider: "gemini".into(),
                project: restart_s.clone(),
                subject: "Revoked before restart".into(),
                body: "Must retry after restart".into(),
                thread_id: "thr_g5_2".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_old.clone(),
            })
            .unwrap();
            run_watchdog_patrol_once(&db5, &cfg, &engine, &tx).await;
            let g_sess = db5
                .list_spawned_sessions(10)
                .unwrap()
                .into_iter()
                .find(|s| s.target_provider == "gemini")
                .unwrap();
            let tok5g = claim_queued_session(&db5, &g_sess.id);
            let _ = ack_spawned_session(
                &db5,
                &tx,
                &g_sess.id,
                AckSpawnedSessionReq {
                    status: "failed".into(),
                    external_session_id: None,
                    output_summary: None,
                    error: Some("cancelled pre-collection".into()),
                    claim_token: Some(tok5g),
                },
            )
            .unwrap();
        }
        // Genuine full restart: remove ONLY this test's keys from process memory AND open fresh `Db::open`!
        let restart_ck = crate::config::canonical_repo_key(&restart_s);
        {
            let mut g = state().lock().unwrap();
            g.promoted_msg_ids.remove("msg_g5_done");
            g.promoted_msg_ids.remove("msg_g5_revoked");
            g.last_wake_by_key.remove(&("codex".into(), restart_ck.clone()));
            g.last_wake_by_key.remove(&("gemini".into(), restart_ck));
        }
        let db5_reopened = Db::open(&gate5_path).unwrap();
        run_watchdog_patrol_once(&db5_reopened, &cfg, &engine, &tx).await;
        let all_s5 = db5_reopened.list_spawned_sessions(10).unwrap();
        let codex_count = all_s5.iter().filter(|s| s.target_provider == "codex").count();
        let gemini_count = all_s5.iter().filter(|s| s.target_provider == "gemini").count();
        assert_eq!(
            codex_count, 1,
            "Gate 5: Completed delivery MUST stay deduplicated across genuine DB close+reopen!"
        );
        assert_eq!(
            gemini_count, 2,
            "Gate 5: Pre-collection revoked delivery MUST retry cleanly after genuine DB close+reopen!"
        );

        // =====================================================================
        // GATE 6 (`M39-01`): Full canonical provider alias parity (`claude-code`,
        // `claude_code`, `agy`, `openai`, `antigravity`) across BOTH immediate ack
        // AND sargable sweep!
        // =====================================================================
        let db_g6 = Db::open(&base.join("gate6_aliases.db")).unwrap();
        let t_a1 = (Utc::now() - chrono::Duration::minutes(8)).to_rfc3339();
        let t_a2 = (Utc::now() - chrono::Duration::minutes(3)).to_rfc3339();
        // Immediate ack: `claude-code` -> `agy`, replied by `antigravity` -> `claude_code`!
        db_g6
            .insert_agent_message(&AgentMessage {
                id: "msg_g6_imm".into(),
                from_provider: "claude-code".into(),
                to_provider: "agy".into(),
                project: alias_s.clone(),
                subject: "Alias immediate".into(),
                body: "work".into(),
                thread_id: "thr_g6_1".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_a1.clone(),
            })
            .unwrap();
        let _ = orchestrator::send_agent_message(
            &db_g6,
            &tx,
            SendAgentMsgReq {
                from_provider: "antigravity".into(),
                to_provider: "claude_code".into(),
                project: Some(alias_s.clone()),
                subject: "Done via alias".into(),
                body: "ok".into(),
                thread_id: Some("thr_g6_1".into()),
                kind: None,
                session_outcome: None,
                session_claim_token: None,
            },
        )
        .unwrap();
        assert!(
            !db_g6
                .list_agent_messages(None, true, 20)
                .unwrap()
                .iter()
                .any(|m| m.id == "msg_g6_imm"),
            "Gate 6 (M39-01): `antigravity -> claude_code` MUST immediately ack `claude-code -> agy`!"
        );
        // Sargable sweep: `claude_code` -> `openai`, replied directly in DB by `codex` -> `claude-code`!
        db_g6
            .insert_agent_message(&AgentMessage {
                id: "msg_g6_sw".into(),
                from_provider: "claude_code".into(),
                to_provider: "openai".into(),
                project: alias_s.clone(),
                subject: "Alias sweep".into(),
                body: "work".into(),
                thread_id: "thr_g6_2".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_a1.clone(),
            })
            .unwrap();
        db_g6
            .insert_agent_message(&AgentMessage {
                id: "msg_g6_sw_reply".into(),
                from_provider: "codex".into(),
                to_provider: "claude-code".into(),
                project: alias_s.clone(),
                subject: "Sweep alias reply".into(),
                body: "done".into(),
                thread_id: "thr_g6_2".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "read".into(),
                created_at: t_a2.clone(),
            })
            .unwrap();
        assert_eq!(
            sweep_replied_peer_messages(&db_g6),
            1,
            "Gate 6 (M39-01): Sargable sweep MUST match `codex -> claude-code` reply against `claude_code -> openai`!"
        );

        // =====================================================================
        // `M39-02`: Sargable `EXPLAIN QUERY PLAN` using `idx_agent_msgs_lower_pair_created_ns`!
        // =====================================================================
        {
            let raw = rusqlite::Connection::open(base.join("gate6_aliases.db")).unwrap();
            let mut stmt = raw
                .prepare(
                    "EXPLAIN QUERY PLAN
                     SELECT id, from_provider, to_provider, project, subject, thread_id,
                            session_outcome, created_at, created_at_ns,
                            checkout_canon_key, checkout_requires_git, checkout_state,
                            COALESCE(execution_verified, 0)
                     FROM agent_messages
                     WHERE LOWER(from_provider) = 'codex'
                       AND LOWER(to_provider) = 'claude'
                       AND created_at_ns >= 1700000000000000000
                     ORDER BY created_at_ns DESC, id DESC
                     LIMIT 500",
                )
                .unwrap();
            let plan: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .map(|x| x.unwrap())
                .collect();
            let plan_joined = plan.join(" | ");
            assert!(
                plan_joined.contains("idx_agent_msgs_lower_pair_created_ns")
                    && plan_joined.contains("created_at_ns>?"),
                "M39-02: Sweep reply query MUST use sargable range seek on `idx_agent_msgs_lower_pair_created_ns`, got: {plan_joined}"
            );
        }

        // =====================================================================
        // `M39-03`: Live reply checkout invalidated between classification & ack ->
        // `ack_unread_message_for_reply_atomic` rejects atomically!
        // =====================================================================
        let db_m3 = Db::open(&base.join("m39_03.db")).unwrap();
        db_m3
            .insert_agent_message(&AgentMessage {
                id: "msg_m39_03_task".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: toctou_child_s.clone(),
                subject: "Child task".into(),
                body: "work".into(),
                thread_id: "thr_m39_03".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_a1.clone(),
            })
            .unwrap();
        db_m3
            .insert_agent_message(&AgentMessage {
                id: "msg_m39_03_reply".into(),
                from_provider: "codex".into(),
                to_provider: "claude".into(),
                project: toctou_child_s.clone(),
                subject: "Child reply".into(),
                body: "done".into(),
                thread_id: "thr_m39_03".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "read".into(),
                created_at: t_a2.clone(),
            })
            .unwrap();
        // Collapse `Child/.git` BEFORE applying atomic ack -> MUST return `false`!
        std::fs::remove_dir_all(reply_toctou_child.join(".git")).unwrap();
        assert!(
            !db_m3
                .ack_unread_message_for_reply_atomic("msg_m39_03_task", "msg_m39_03_reply")
                .unwrap(),
            "M39-03: Reply checkout invalidated before atomic ack MUST be rejected!"
        );

        // =====================================================================
        // `M39-04`: Full git-check-ref-format, multi-line HEAD, conflicting worktree
        // =====================================================================
        assert!(
            crate::config::snapshot_checkout_identity_strict(&ref_bad_repo.to_string_lossy()).is_err(),
            "M39-04: `refs/heads/bad.lock` MUST be rejected!"
        );
        assert!(
            crate::config::snapshot_checkout_identity_strict(&ref_slash_repo.to_string_lossy()).is_err(),
            "M39-04: `refs/heads//main` MUST be rejected!"
        );
        assert!(
            crate::config::snapshot_checkout_identity_strict(&ref_multi_repo.to_string_lossy()).is_err(),
            "M39-04: Multi-line HEAD MUST be rejected!"
        );
        assert!(
            crate::config::snapshot_checkout_identity_strict(&wt_conflict_repo.to_string_lossy()).is_err(),
            "M39-04: Conflicting duplicate `[core] worktree` entries MUST be rejected!"
        );

        // =====================================================================
        // `M39-05`: Provenance-aware contamination heal preserves genuine Git
        // history when older non-Git session coexists with Git evidence!
        // =====================================================================
        let m5_path = base.join("m39_05_prov.db");
        let gh_ck = crate::config::canonical_repo_key(&genuine_hist_s);
        // Strip `.git` to simulate a genuine historical Git repo whose `.git` was later removed
        std::fs::remove_dir_all(genuine_hist_repo.join(".git")).unwrap();
        {
            let raw = rusqlite::Connection::open(&m5_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE spawned_sessions (
                    id TEXT PRIMARY KEY, target_provider TEXT NOT NULL, requested_by TEXT NOT NULL,
                    model TEXT, repo_path TEXT NOT NULL, project TEXT NOT NULL DEFAULT 'global',
                    title TEXT NOT NULL, prompt TEXT NOT NULL, mode TEXT NOT NULL DEFAULT 'cli_autonomous',
                    status TEXT NOT NULL DEFAULT 'queued', external_session_id TEXT, output_summary TEXT,
                    error TEXT, created_at TEXT NOT NULL, started_at TEXT, finished_at TEXT,
                    delivered_msg_ids TEXT NOT NULL DEFAULT '[]', delivery_trusted INTEGER NOT NULL DEFAULT 0,
                    state_updated_at TEXT, checkout_canon_key TEXT, checkout_requires_git INTEGER
                );
                CREATE TABLE agent_messages (
                    id TEXT PRIMARY KEY, from_provider TEXT NOT NULL, to_provider TEXT NOT NULL,
                    project TEXT NOT NULL DEFAULT 'global', subject TEXT NOT NULL, body TEXT NOT NULL,
                    thread_id TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'note', session_outcome TEXT,
                    status TEXT NOT NULL DEFAULT 'unread', created_at TEXT NOT NULL,
                    checkout_canon_key TEXT, checkout_requires_git INTEGER
                );
                CREATE TABLE known_checkouts (
                    raw_norm TEXT PRIMARY KEY, repo_path TEXT NOT NULL, display_name TEXT,
                    had_own_git_root INTEGER NOT NULL DEFAULT 0, checkout_canon_key TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );",
            )
            .unwrap();
            // Older non-Git session (`checkout_requires_git = 0`) PLUS genuine Git message (`checkout_requires_git = 1`)!
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, created_at, checkout_canon_key, checkout_requires_git)
                 VALUES ('ses_m5_old_nongit', 'codex', 'claude', ?1, 'GenuineHistRepo', 'Old', 'p', 'antigravity_queue', 'succeeded', ?2, ?3, 0)",
                rusqlite::params![genuine_hist_s, t_a1, gh_ck],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, status, created_at, checkout_canon_key, checkout_requires_git)
                 VALUES ('msg_m5_git_ev', 'claude', 'codex', ?1, 'Git era', 'body', 'thr_m5', 'read', ?2, ?3, 1)",
                rusqlite::params![genuine_hist_s, t_a2, gh_ck],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO known_checkouts (raw_norm, repo_path, display_name, had_own_git_root, checkout_canon_key, updated_at)
                 VALUES (?1, ?2, 'GenuineHistRepo', 1, ?1, ?3)",
                rusqlite::params![gh_ck, genuine_hist_s, t_a2],
            )
            .unwrap();
        }
        let db_m5 = Db::open(&m5_path).unwrap();
        let rec_m5 = db_m5
            .list_known_checkouts()
            .unwrap()
            .into_iter()
            .find(|r| r.raw_norm == gh_ck)
            .unwrap();
        assert!(
            rec_m5.had_own_git_root,
            "M39-05: Genuine Git history with `agent_messages.checkout_requires_git = 1` MUST be preserved at `had_own_git_root = 1`!"
        );

        // =====================================================================
        // `M39-06` + `L39-02`: Non-legacy NULL-token active row rejected;
        // migrated `legacy_unclaimed` missing checkout reconciled on `succeeded`;
        // `ExternalRelay` submitting `queued -> queued` rejected!
        // =====================================================================
        let db_m6 = Db::open(&base.join("m39_06.db")).unwrap();
        db_m6
            .insert_spawned_session(&SpawnedSession {
                id: "ses_corrupt_nonlegacy".into(),
                target_provider: "gemini".into(),
                requested_by: "codex".into(),
                model: None,
                repo_path: work_s.clone(),
                project: "WorkRepo".into(),
                title: "Corrupt non-legacy".into(),
                prompt: "p".into(),
                mode: "antigravity_queue".into(),
                status: "dispatched_to_app".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                created_at: t_now.clone(),
                started_at: Some(t_now.clone()),
                finished_at: None,
                delivered_msg_ids: vec![],
                delivery_trusted: false,
            })
            .unwrap();
        assert!(matches!(
            ack_spawned_session(
                &db_m6,
                &tx,
                "ses_corrupt_nonlegacy",
                AckSpawnedSessionReq {
                    status: "succeeded".into(),
                    external_session_id: None,
                    output_summary: Some("done".into()),
                    error: None,
                    claim_token: None,
                },
            ),
            Err(crate::db::SessionTransitionError::ClaimConflict { .. })
        ));
        // L39-02: `queued -> queued` via ExternalRelay MUST fail with `IllegalTransition`!
        let q_l2 = spawn_provider_session(
            db_m6.clone(),
            cfg.clone(),
            engine.clone(),
            tx.clone(),
            SpawnSessionReq {
                target_provider: "gemini".into(),
                requested_by: "codex".into(),
                model: None,
                repo_path: work_s.clone(),
                project: None,
                title: "L39-02 queued self".into(),
                prompt: "p".into(),
                keep_listening: false,
                allow_parallel: true,
            },
        )
        .await
        .unwrap();
        let tok_l2 = claim_queued_session(&db_m6, &q_l2.id);
        assert!(matches!(
            ack_spawned_session(
                &db_m6,
                &tx,
                &q_l2.id,
                AckSpawnedSessionReq {
                    status: "queued".into(),
                    external_session_id: Some("conv_pre".into()),
                    output_summary: None,
                    error: None,
                    claim_token: Some(tok_l2),
                },
            ),
            Err(crate::db::SessionTransitionError::IllegalTransition { .. })
        ));
        // Migrated `legacy_unclaimed=1` active row missing `checkout_canon_key` reconciles on `succeeded`!
        let m6_leg_path = base.join("m39_06_leg.db");
        {
            let raw = rusqlite::Connection::open(&m6_leg_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE spawned_sessions (
                    id TEXT PRIMARY KEY, target_provider TEXT NOT NULL, requested_by TEXT NOT NULL,
                    model TEXT, repo_path TEXT NOT NULL, project TEXT NOT NULL DEFAULT 'global',
                    title TEXT NOT NULL, prompt TEXT NOT NULL, mode TEXT NOT NULL DEFAULT 'cli_autonomous',
                    status TEXT NOT NULL DEFAULT 'queued', external_session_id TEXT, output_summary TEXT,
                    error TEXT, created_at TEXT NOT NULL, started_at TEXT, finished_at TEXT,
                    delivered_msg_ids TEXT NOT NULL DEFAULT '[]', delivery_trusted INTEGER NOT NULL DEFAULT 0,
                    state_updated_at TEXT, checkout_canon_key TEXT, checkout_requires_git INTEGER
                );",
            )
            .unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, created_at, started_at)
                 VALUES ('ses_m6_legacy_null_ck', 'gemini', 'codex', ?1, 'WorkRepo', 'Old null ck', 'p', 'antigravity_queue', 'running', ?2, ?2)",
                rusqlite::params![work_s, t_now],
            )
            .unwrap();
            let work_ck = crate::config::canonical_repo_key(&work_s);
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, created_at, started_at, checkout_canon_key, checkout_requires_git)
                 VALUES ('ses_m6_legacy_with_ck', 'gemini', 'codex', ?1, 'WorkRepo', 'Old with ck', 'p', 'antigravity_queue', 'dispatched_to_app', ?2, ?2, ?3, 1)",
                rusqlite::params![work_s, t_now, work_ck],
            )
            .unwrap();
        }
        let db_m6_leg = Db::open(&m6_leg_path).unwrap();
        // Missing-checkout legacy row rejects non-terminal `running` with `CheckoutInvalidated`!
        assert!(matches!(
            ack_spawned_session(
                &db_m6_leg,
                &tx,
                "ses_m6_legacy_null_ck",
                AckSpawnedSessionReq {
                    status: "running".into(),
                    external_session_id: Some("conv_injected".into()),
                    output_summary: None,
                    error: None,
                    claim_token: None,
                },
            ),
            Err(crate::db::SessionTransitionError::CheckoutInvalidated { .. })
        ));
        // Valid-checkout legacy row STILL disallows injecting a brand-new `external_session_id` before `succeeded` (`ClaimConflict`)!
        assert!(matches!(
            ack_spawned_session(
                &db_m6_leg,
                &tx,
                "ses_m6_legacy_with_ck",
                AckSpawnedSessionReq {
                    status: "running".into(),
                    external_session_id: Some("conv_injected".into()),
                    output_summary: None,
                    error: None,
                    claim_token: None,
                },
            ),
            Err(crate::db::SessionTransitionError::ClaimConflict { .. })
        ));
        let leg_ok = ack_spawned_session(
            &db_m6_leg,
            &tx,
            "ses_m6_legacy_null_ck",
            AckSpawnedSessionReq {
                status: "succeeded".into(),
                external_session_id: None,
                output_summary: Some("Reconciled".into()),
                error: None,
                claim_token: None,
            },
        )
        .expect("M39-06: Genuinely migrated `legacy_unclaimed` row missing checkout MUST reconcile on `succeeded`!");
        assert_eq!(leg_ok.status, "succeeded");

        // =====================================================================
        // `M39-07`: Date-only `"2099-01-01"` malformed `claim_expires_at` recovered
        // AND sub-millisecond `.000100+02:00` < `.000200Z` exact UTC ordering!
        // =====================================================================
        let db_m7 = Db::open(&base.join("m39_07.db")).unwrap();
        db_m7
            .insert_spawned_session(&SpawnedSession {
                id: "ses_m7_later_200us".into(),
                target_provider: "gemini".into(),
                requested_by: "codex".into(),
                model: None,
                repo_path: work_s.clone(),
                project: "WorkRepo".into(),
                title: "Later 200us".into(),
                prompt: "p".into(),
                mode: "antigravity_queue".into(),
                status: "queued".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                created_at: "2026-12-18T08:00:00.000200Z".into(),
                started_at: None,
                finished_at: None,
                delivered_msg_ids: vec![],
                delivery_trusted: false,
            })
            .unwrap();
        db_m7
            .insert_spawned_session(&SpawnedSession {
                id: "ses_m7_earlier_100us".into(),
                target_provider: "gemini".into(),
                requested_by: "codex".into(),
                model: None,
                repo_path: work_s.clone(),
                project: "WorkRepo".into(),
                title: "Earlier 100us + date-only corrupt expiry".into(),
                prompt: "p".into(),
                mode: "antigravity_queue".into(),
                status: "queued".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                created_at: "2026-12-18T10:00:00.000100+02:00".into(),
                started_at: None,
                finished_at: None,
                delivered_msg_ids: vec![],
                delivery_trusted: false,
            })
            .unwrap();
        {
            let raw = rusqlite::Connection::open(base.join("m39_07.db")).unwrap();
            raw.execute(
                "UPDATE spawned_sessions SET claim_token = 'clm_dateonly', claim_expires_at = '2099-01-01' WHERE id = 'ses_m7_earlier_100us'",
                [],
            )
            .unwrap();
        }
        let m7_first = list_validated_queued_dispatches(&db_m7, &tx, Some("gemini"), 1);
        assert_eq!(m7_first.len(), 1);
        assert_eq!(
            m7_first[0].session.id, "ses_m7_earlier_100us",
            "M39-07: Date-only `'2099-01-01'` MUST recover AND `.000100+02:00` MUST sort strictly before `.000200Z`!"
        );

        drop(db_g2);
        drop(db_g3);
        drop(db_g4);
        drop(db5_reopened);
        drop(db_g6);
        drop(db_m3);
        drop(db_m5);
        drop(db_m6);
        drop(db_m6_leg);
        drop(db_m7);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Cycle 41 comprehensive hardening suite covering ALL 4 Codex Priority Regression Cases +
    /// H40-01..04 + M40-01..05 + L40-01..03!
    #[tokio::test]
    async fn cycle41_h40_01_04_m40_01_05_l40_01_03_hardening_suite() {
        let base = std::env::temp_dir().join(format!(
            "eq_c41_{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        let rearm_repo = base.join("RearmRepo");
        let auth_repo = base.join("AuthRepo");
        let c39_repo = base.join("C39Repo");
        let cli_repo = base.join("CliDedupRepo");
        let proj_a = base.join("StarveProjA");
        let proj_b = base.join("StarveProjB");
        let sep_wt = base.join("SeparateWt");
        let sep_git = base.join("external_sep.git");
        let bare_wt = base.join("BareHijackWt");
        let bare_git = base.join("external_bare.git");
        let comment_repo = base.join("CommentConfigRepo");
        let reply_parent = base.join("ReplyOnlyParent");
        let reply_child = reply_parent.join("ReplyOnlyChild");
        let conc_repo = base.join("ConcRevokeRepo");

        for d in [
            &rearm_repo,
            &auth_repo,
            &c39_repo,
            &cli_repo,
            &proj_a,
            &proj_b,
            &sep_wt,
            &sep_git,
            &bare_wt,
            &bare_git,
            &comment_repo,
            &reply_parent,
            &reply_child,
            &conc_repo,
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        for d in [
            &rearm_repo,
            &auth_repo,
            &c39_repo,
            &cli_repo,
            &proj_a,
            &proj_b,
            &comment_repo,
            &reply_parent,
            &reply_child,
            &conc_repo,
        ] {
            init_mock_git_repo(d);
        }

        let rearm_s = rearm_repo.to_string_lossy().to_string();
        let auth_s = auth_repo.to_string_lossy().to_string();
        let c39_s = c39_repo.to_string_lossy().to_string();
        let cli_s = cli_repo.to_string_lossy().to_string();
        let proj_a_s = proj_a.to_string_lossy().to_string();
        let proj_b_s = proj_b.to_string_lossy().to_string();
        let reply_parent_s = reply_parent.to_string_lossy().to_string();
        let reply_child_s = reply_child.to_string_lossy().to_string();
        let conc_s = conc_repo.to_string_lossy().to_string();

        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _rx) = broadcast::channel::<String>(64);
        let t_old = (Utc::now() - chrono::Duration::minutes(12)).to_rfc3339();
        let t_now = Utc::now().to_rfc3339();
        let _ = set_auto_wake_enabled(true);

        // =====================================================================
        // PRIORITY CASE 1 (`H40-01`): Production rearm -> genuine DB close &
        // `Db::open()` reopen -> delivery NEVER resurrects -> Watchdog patrol
        // dispatches fresh retry WITHOUT manually clearing Watchdog state!
        // =====================================================================
        let h40_1_path = base.join("h40_01_rearm.db");
        {
            let db1 = Db::open(&h40_1_path).unwrap();
            db1.record_known_checkout(&rearm_s, Some("RearmRepo")).unwrap();
            db1.insert_agent_message(&AgentMessage {
                id: "msg_h40_01".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: rearm_s.clone(),
                subject: "Uncertain timeout retry".into(),
                body: "Must retry cleanly after production rearm + DB reopen".into(),
                thread_id: "thr_h40_01".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_old.clone(),
            })
            .unwrap();
            run_watchdog_patrol_once(&db1, &cfg, &engine, &tx).await;
            let s1 = db1.list_spawned_sessions(10).unwrap();
            assert_eq!(s1.len(), 1);
            let tok1 = claim_queued_session(&db1, &s1[0].id);
            let _ = ack_spawned_session(
                &db1,
                &tx,
                &s1[0].id,
                AckSpawnedSessionReq {
                    status: "dispatched_to_app".into(),
                    external_session_id: None,
                    output_summary: None,
                    error: None,
                    claim_token: Some(tok1),
                },
            )
            .unwrap();
            // 50m timeout -> `uncertain_timeout`
            let after_50m = Utc::now() + chrono::Duration::minutes(50);
            assert!(
                db1.expire_stale_spawned_session_atomic(&s1[0].id, after_50m)
                    .unwrap()
                    .is_some()
            );
            // Call production rearm handler (NO manual clearing of promoted_msg_ids/last_wake_by_key!)
            assert!(
                rearm_message_delivery_and_clear_watchdog(&db1, &tx, "msg_h40_01").unwrap(),
                "H40-01: Production rearm MUST succeed on uncertain_timeout!"
            );
        }
        // Genuine DB close + `Db::open()` reopen -> migration MUST NOT resurrect deleted delivery!
        let db1_reopened = Db::open(&h40_1_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&h40_1_path).unwrap();
            let resurrected: i64 = raw
                .query_row(
                    "SELECT COUNT(*) FROM message_deliveries WHERE msg_id = 'msg_h40_01'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                resurrected, 0,
                "H40-01: `Db::open()` migration MUST NEVER resurrect a rearmed delivery!"
            );
        }
        // Watchdog patrol dispatches fresh retry WITHOUT any manual in-memory state wipe!
        run_watchdog_patrol_once(&db1_reopened, &cfg, &engine, &tx).await;
        assert_eq!(
            db1_reopened.list_spawned_sessions(10).unwrap().len(),
            2,
            "H40-01: Watchdog MUST dispatch rearmed mission cleanly after production rearm + DB reopen!"
        );

        // =====================================================================
        // PRIORITY CASE 2 (`H40-02`): Unauthorized terminal report against a REAL
        // Watchdog-created session with non-empty `delivered_msg_ids` MUST NOT
        // mark source mission `'read'` (neither immediate nor sweep!), allowing
        // subsequent pre-opening failure to retry cleanly!
        // =====================================================================
        let db2 = Db::open(&base.join("h40_02_auth.db")).unwrap();
        db2.record_known_checkout(&auth_s, Some("AuthRepo")).unwrap();
        db2.insert_agent_message(&AgentMessage {
            id: "msg_h40_02_src".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: auth_s.clone(),
            subject: "Critical watchdog mission".into(),
            body: "Must NOT be consumed by unauthenticated terminal report".into(),
            thread_id: "thr_h40_02".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: t_old.clone(),
        })
        .unwrap();
        run_watchdog_patrol_once(&db2, &cfg, &engine, &tx).await;
        let s2 = db2.list_spawned_sessions(10).unwrap();
        assert_eq!(s2.len(), 1);
        assert_eq!(s2[0].delivered_msg_ids, vec!["msg_h40_02_src".to_string()]);
        // (a) While still `queued`, send unauthenticated terminal report -> MUST leave session `queued` AND source `unread`!
        let _ = orchestrator::send_agent_message(
            &db2,
            &tx,
            SendAgentMsgReq {
                from_provider: "codex".into(),
                to_provider: "claude".into(),
                project: Some(auth_s.clone()),
                subject: "Spoofed queued terminal".into(),
                body: "done".into(),
                thread_id: Some(s2[0].id.clone()),
                kind: None,
                session_outcome: Some(crate::db::AgentMessageOutcome::Succeeded),
                session_claim_token: None,
            },
        )
        .unwrap();
        assert_eq!(sweep_replied_peer_messages(&db2), 0);
        assert!(
            db2.list_agent_messages(Some("codex"), true, 20)
                .unwrap()
                .iter()
                .any(|m| m.id == "msg_h40_02_src"),
            "H40-02: Unauthenticated terminal report on queued session MUST NOT mark delivered mission read!"
        );
        // (b) Claim + dispatch (`dispatched_to_app`, no ext_id), then send terminal report with WRONG token -> STILL `unread`!
        let tok2 = claim_queued_session(&db2, &s2[0].id);
        let _ = ack_spawned_session(
            &db2,
            &tx,
            &s2[0].id,
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: None,
                output_summary: None,
                error: None,
                claim_token: Some(tok2.clone()),
            },
        )
        .unwrap();
        let _ = orchestrator::send_agent_message(
            &db2,
            &tx,
            SendAgentMsgReq {
                from_provider: "codex".into(),
                to_provider: "claude".into(),
                project: Some(auth_s.clone()),
                subject: "Wrong token terminal".into(),
                body: "done".into(),
                thread_id: Some(s2[0].id.clone()),
                kind: None,
                session_outcome: Some(crate::db::AgentMessageOutcome::Succeeded),
                session_claim_token: Some("clm_wrong_token_h40_02".into()),
            },
        )
        .unwrap();
        assert_eq!(sweep_replied_peer_messages(&db2), 0);
        assert_eq!(
            db2.get_spawned_session(&s2[0].id).unwrap().unwrap().status,
            "dispatched_to_app"
        );
        assert!(
            db2.list_agent_messages(Some("codex"), true, 20)
                .unwrap()
                .iter()
                .any(|m| m.id == "msg_h40_02_src"),
            "H40-02: Wrong-token terminal report on claimed Watchdog session MUST NOT mark source mission read!"
        );
        // (c) Legitimate collector reports pre-opening `failed` -> once active-peer liveness (>8m)
        //     expires, Watchdog retries `msg_h40_02_src` cleanly!
        let _ = ack_spawned_session(
            &db2,
            &tx,
            &s2[0].id,
            AckSpawnedSessionReq {
                status: "failed".into(),
                external_session_id: None,
                output_summary: None,
                error: Some("failed pre-open".into()),
                claim_token: Some(tok2),
            },
        )
        .unwrap();
        {
            let aged_10m = (Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
            let raw = rusqlite::Connection::open(base.join("h40_02_auth.db")).unwrap();
            raw.execute(
                "UPDATE agent_messages SET created_at = ?1 WHERE from_provider = 'codex'",
                rusqlite::params![aged_10m],
            )
            .unwrap();
            raw.execute(
                "UPDATE events SET created_at = ?1 WHERE provider = 'codex'",
                rusqlite::params![aged_10m],
            )
            .unwrap();
        }
        run_watchdog_patrol_once(&db2, &cfg, &engine, &tx).await;
        assert_eq!(
            db2.list_spawned_sessions(10).unwrap().len(),
            2,
            "H40-02: Source mission preserved as unread MUST retry after legitimate pre-opening failure!"
        );

        // =====================================================================
        // PRIORITY CASE 3 (`H40-03`): Upgrade from Cycle 39 schema (ALREADY
        // having `claim_token`!) containing a corrupted active NULL-token Relay
        // session -> MUST keep `legacy_unclaimed = 0` and reject tokenless ACK!
        // =====================================================================
        let h40_3_path = base.join("h40_03_c39_upgrade.db");
        let c39_ck = crate::config::canonical_repo_key(&c39_s);
        {
            let raw = rusqlite::Connection::open(&h40_3_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE spawned_sessions (
                    id TEXT PRIMARY KEY, target_provider TEXT NOT NULL, requested_by TEXT NOT NULL,
                    model TEXT, repo_path TEXT NOT NULL, project TEXT NOT NULL DEFAULT 'global',
                    title TEXT NOT NULL, prompt TEXT NOT NULL, mode TEXT NOT NULL DEFAULT 'cli_autonomous',
                    status TEXT NOT NULL DEFAULT 'queued', external_session_id TEXT, output_summary TEXT,
                    error TEXT, created_at TEXT NOT NULL, started_at TEXT, finished_at TEXT,
                    delivered_msg_ids TEXT NOT NULL DEFAULT '[]', delivery_trusted INTEGER NOT NULL DEFAULT 0,
                    state_updated_at TEXT, checkout_canon_key TEXT, checkout_requires_git INTEGER,
                    claim_token TEXT, claim_expires_at TEXT, spawn_notification_msg_id TEXT
                );",
            )
            .unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (
                    id, target_provider, requested_by, repo_path, project, title, prompt, mode,
                    status, created_at, started_at, checkout_canon_key, checkout_requires_git, claim_token
                 ) VALUES (
                    'ses_c39_corrupt_null_tok', 'gemini', 'codex', ?1, 'C39Repo', 'Corrupt C39', 'p',
                    'antigravity_queue', 'running', ?2, ?2, ?3, 1, NULL
                 )",
                rusqlite::params![c39_s, t_now, c39_ck],
            )
            .unwrap();
        }
        let db3 = Db::open(&h40_3_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&h40_3_path).unwrap();
            let leg_flag: i64 = raw
                .query_row(
                    "SELECT legacy_unclaimed FROM spawned_sessions WHERE id = 'ses_c39_corrupt_null_tok'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                leg_flag, 0,
                "H40-03: Upgraded Cycle 39 DB (which ALREADY had `claim_token`) MUST NOT grant `legacy_unclaimed = 1`!"
            );
        }
        assert!(matches!(
            ack_spawned_session(
                &db3,
                &tx,
                "ses_c39_corrupt_null_tok",
                AckSpawnedSessionReq {
                    status: "succeeded".into(),
                    external_session_id: None,
                    output_summary: Some("hijack".into()),
                    error: None,
                    claim_token: None,
                },
            ),
            Err(crate::db::SessionTransitionError::ClaimConflict { .. })
        ));

        // =====================================================================
        // PRIORITY CASE 4 (`H40-04`): Successful CLI execution whose
        // `activate_session_delivery_trust` failed (`delivery_trusted = 0`,
        // `status = 'succeeded'`, `started_at = Some(...)`) + genuine DB close &
        // reopen MUST preserve terminal deduplication (0 duplicate spawns)!
        // =====================================================================
        let h40_4_path = base.join("h40_04_cli_dedup.db");
        {
            let db4 = Db::open(&h40_4_path).unwrap();
            db4.record_known_checkout(&cli_s, Some("CliDedupRepo")).unwrap();
            db4.insert_agent_message(&AgentMessage {
                id: "msg_h40_04_cli".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: cli_s.clone(),
                subject: "CLI executed once".into(),
                body: "Must stay deduped even if trust activation failed".into(),
                thread_id: "thr_h40_04".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_old.clone(),
            })
            .unwrap();
            let cli_ck = crate::config::canonical_repo_key(&cli_s);
            assert!(
                db4.insert_spawned_session_if_no_active_conflict(
                    &SpawnedSession {
                        id: "ses_h40_04_cli".into(),
                        target_provider: "codex".into(),
                        requested_by: "claude".into(),
                        model: None,
                        repo_path: cli_s.clone(),
                        project: "CliDedupRepo".into(),
                        title: "[Auto-Wake] CLI".into(),
                        prompt: "p".into(),
                        mode: "cli_autonomous".into(),
                        status: "running".into(),
                        external_session_id: None,
                        output_summary: None,
                        error: None,
                        created_at: t_old.clone(),
                        started_at: Some(t_old.clone()),
                        finished_at: None,
                        delivered_msg_ids: vec!["msg_h40_04_cli".into()],
                        // Simulate `activate_session_delivery_trust` failure (`delivery_trusted = false`)!
                        delivery_trusted: false,
                    },
                    &cli_ck,
                )
                .unwrap()
            );
            // CLI finishes cleanly via InternalDaemon while `delivery_trusted` is still 0!
            let _ = db4
                .transition_spawned_session_atomic(
                    "ses_h40_04_cli",
                    "succeeded",
                    Some("ext_cli_ok".into()),
                    Some("Done".into()),
                    None,
                    &t_now,
                    crate::db::SessionTransitionActor::InternalDaemon,
                )
                .unwrap();
        }
        // Reopen fresh DB -> terminal delivery MUST survive migration & prevent duplicate Watchdog spawn!
        let db4_reopened = Db::open(&h40_4_path).unwrap();
        run_watchdog_patrol_once(&db4_reopened, &cfg, &engine, &tx).await;
        assert_eq!(
            db4_reopened.list_spawned_sessions(10).unwrap().len(),
            1,
            "H40-04: Executed CLI session with failed trust activation MUST remain deduplicated after DB reopen!"
        );

        // =====================================================================
        // `M40-01`: Starvation-free keyset-paginated sweep across 520 synthetic
        // unread rows + 520 newer unrelated replies!
        // =====================================================================
        let db_m1 = Db::open(&base.join("m40_01_starve.db")).unwrap();
        let base_t = Utc::now() - chrono::Duration::seconds(2000);
        for i in 0..520 {
            let ts = (base_t + chrono::Duration::seconds(i)).to_rfc3339();
            db_m1
                .insert_agent_message(&AgentMessage {
                    id: format!("msg_synth_noise_{i:04}"),
                    from_provider: "claude".into(),
                    to_provider: "codex".into(),
                    project: proj_b_s.clone(),
                    subject: format!("[Spawn ses_noise_{i:04}] Noise"),
                    body: "b".into(),
                    thread_id: format!("ses_noise_{i:04}"),
                    kind: crate::db::AgentMessageKind::Note,
                    session_outcome: None,
                    status: "unread".into(),
                    created_at: ts,
                })
                .unwrap();
        }
        // #521 actionable unread task on Project A
        let t_a_task = (base_t + chrono::Duration::seconds(600)).to_rfc3339();
        let t_a_reply = (base_t + chrono::Duration::seconds(650)).to_rfc3339();
        db_m1
            .insert_agent_message(&AgentMessage {
                id: "msg_proj_a_target".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: proj_a_s.clone(),
                subject: "Actionable Project A task".into(),
                body: "Do work on A".into(),
                thread_id: "thr_proj_a".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_a_task,
            })
            .unwrap();
        db_m1
            .insert_agent_message(&AgentMessage {
                id: "msg_proj_a_reply".into(),
                from_provider: "codex".into(),
                to_provider: "claude".into(),
                project: proj_a_s.clone(),
                subject: "Done on Project A".into(),
                body: "OK".into(),
                thread_id: "thr_proj_a".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "read".into(),
                created_at: t_a_reply,
            })
            .unwrap();
        // 520 NEWER unrelated replies on Project B trying to bury `msg_proj_a_reply` past page 1!
        for i in 0..520 {
            let ts = (base_t + chrono::Duration::seconds(700 + i)).to_rfc3339();
            db_m1
                .insert_agent_message(&AgentMessage {
                    id: format!("msg_proj_b_reply_{i:04}"),
                    from_provider: "codex".into(),
                    to_provider: "claude".into(),
                    project: proj_b_s.clone(),
                    subject: format!("Reply B {i}"),
                    body: "b".into(),
                    thread_id: format!("thr_b_{i:04}"),
                    kind: crate::db::AgentMessageKind::Note,
                    session_outcome: None,
                    status: "read".into(),
                    created_at: ts,
                })
                .unwrap();
        }
        assert_eq!(
            sweep_replied_peer_messages(&db_m1),
            1,
            "M40-01: Keyset-paginated sweep MUST acknowledge Project A task past 520 synthetic unreads & 520 newer Project B replies!"
        );

        // =====================================================================
        // `M40-03`: Orphaned delivery whose `msg_id` is absent from its trusted
        // session's `delivered_msg_ids` is deleted; Cycle 39 failed delivery
        // marked `'completed'` upgrades to `'failed_after_handoff'` & rearms!
        // =====================================================================
        let m40_3_path = base.join("m40_03_reconcile.db");
        {
            let db_seed = Db::open(&m40_3_path).unwrap();
            db_seed
                .insert_spawned_session(&SpawnedSession {
                    id: "ses_m40_03_owner".into(),
                    target_provider: "codex".into(),
                    requested_by: "claude".into(),
                    model: None,
                    repo_path: rearm_s.clone(),
                    project: "RearmRepo".into(),
                    title: "Failed C39".into(),
                    prompt: "p".into(),
                    mode: "antigravity_queue".into(),
                    status: "failed".into(),
                    external_session_id: Some("conv_old".into()),
                    output_summary: None,
                    error: Some("post handoff err".into()),
                    created_at: t_old.clone(),
                    started_at: Some(t_old.clone()),
                    finished_at: Some(t_now.clone()),
                    delivered_msg_ids: vec!["msg_c39_failed_completed".into()],
                    delivery_trusted: true,
                })
                .unwrap();
            let raw = rusqlite::Connection::open(&m40_3_path).unwrap();
            // Stale orphan belonging to trusted session, NOT in `delivered_msg_ids`!
            raw.execute(
                "INSERT INTO message_deliveries (msg_id, session_id, status, updated_at)
                 VALUES ('msg_orphan_not_in_list', 'ses_m40_03_owner', 'completed', ?1)",
                rusqlite::params![t_now],
            )
            .unwrap();
            // Cycle 39 failed delivery previously labeled `'completed'`!
            raw.execute(
                "INSERT OR REPLACE INTO message_deliveries (msg_id, session_id, status, updated_at)
                 VALUES ('msg_c39_failed_completed', 'ses_m40_03_owner', 'completed', ?1)",
                rusqlite::params![t_now],
            )
            .unwrap();
        }
        let db_m3_rec = Db::open(&m40_3_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&m40_3_path).unwrap();
            let orphan_cnt: i64 = raw
                .query_row(
                    "SELECT COUNT(*) FROM message_deliveries WHERE msg_id = 'msg_orphan_not_in_list'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                orphan_cnt, 0,
                "M40-03: Delivery whose `msg_id` is absent from session's `delivered_msg_ids` MUST be removed!"
            );
            let upgraded_st: String = raw
                .query_row(
                    "SELECT status FROM message_deliveries WHERE msg_id = 'msg_c39_failed_completed'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                upgraded_st, "failed_after_handoff",
                "M40-03: Cycle 39 failed delivery marked `completed` MUST upgrade to `failed_after_handoff`!"
            );
        }
        assert!(
            rearm_message_delivery_and_clear_watchdog(&db_m3_rec, &tx, "msg_c39_failed_completed")
                .unwrap(),
            "M40-03: Upgraded Cycle 39 failed delivery MUST now be rearmable!"
        );

        // =====================================================================
        // `M40-04`: `[core] # comment` config header + genuine non-bare
        // `--separate-git-dir` without `core.worktree` (while bare hijack fails!)
        // =====================================================================
        {
            let comment_canon = std::fs::canonicalize(&comment_repo).unwrap();
            std::fs::write(
                comment_repo.join(".git").join("config"),
                format!(
                    "[core] # inline comment on header\n\tworktree = {} ; trailing comment\n",
                    comment_canon.to_string_lossy().replace('\\', "/")
                ),
            )
            .unwrap();
            assert!(
                crate::config::snapshot_checkout_identity_strict(&comment_repo.to_string_lossy()).is_ok(),
                "M40-04: Valid `[core] # comment` config MUST pass Git validation!"
            );

            // Genuine separate-git-dir (non-bare, NOT named `.git`, no `core.worktree`)
            std::fs::create_dir_all(sep_git.join("objects")).unwrap();
            std::fs::write(sep_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::write(sep_git.join("config"), "[core]\n\tbare = false\n").unwrap();
            let sep_git_canon = std::fs::canonicalize(&sep_git).unwrap();
            std::fs::write(
                sep_wt.join(".git"),
                format!("gitdir: {}\n", sep_git_canon.to_string_lossy().replace('\\', "/")),
            )
            .unwrap();
            assert!(
                crate::config::snapshot_checkout_identity_strict(&sep_wt.to_string_lossy()).is_ok(),
                "M40-04: Genuine non-bare `--separate-git-dir` without `core.worktree` MUST pass!"
            );

            // Bare external repo MUST still fail!
            std::fs::create_dir_all(bare_git.join("objects")).unwrap();
            std::fs::write(bare_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::write(bare_git.join("config"), "[core]\n\tbare = true\n").unwrap();
            let bare_git_canon = std::fs::canonicalize(&bare_git).unwrap();
            std::fs::write(
                bare_wt.join(".git"),
                format!("gitdir: {}\n", bare_git_canon.to_string_lossy().replace('\\', "/")),
            )
            .unwrap();
            assert!(
                crate::config::snapshot_checkout_identity_strict(&bare_wt.to_string_lossy()).is_err(),
                "M40-04: `.git` pointer targeting a bare repository without `core.worktree` MUST fail!"
            );
        }

        // =====================================================================
        // `L40-03`: Isolated reply-only invalidation (target intact on ParentP!)
        // + genuine concurrent `Db::open()` interleaved with revocation!
        // =====================================================================
        let db_reply_only = Db::open(&base.join("l40_03_reply_only.db")).unwrap();
        db_reply_only
            .insert_agent_message(&AgentMessage {
                id: "msg_l40_parent_intact".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: reply_parent_s.clone(),
                subject: "Parent intact".into(),
                body: "stay unread".into(),
                thread_id: "thr_l40_ro".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_old.clone(),
            })
            .unwrap();
        db_reply_only
            .insert_agent_message(&AgentMessage {
                id: "msg_l40_child_reply".into(),
                from_provider: "codex".into(),
                to_provider: "claude".into(),
                project: reply_child_s.clone(),
                subject: "Child reply".into(),
                body: "done".into(),
                thread_id: "thr_l40_ro".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "read".into(),
                created_at: t_now.clone(),
            })
            .unwrap();
        // Strip ONLY `ReplyOnlyChild/.git` (leaving `ReplyOnlyParent` 100% healthy!)
        std::fs::remove_dir_all(reply_child.join(".git")).unwrap();
        assert!(
            !db_reply_only
                .ack_unread_message_for_reply_atomic("msg_l40_parent_intact", "msg_l40_child_reply")
                .unwrap(),
            "L40-03: Isolated reply-only collapse MUST reject ack while target on healthy ParentP stays intact!"
        );

        // True concurrent interleaving: 3 threads call `Db::open()` AT THE SAME BARRIER as 1 thread
        // revoking a queued session!
        let conc_path = base.join("l40_03_conc_open_revoke.db");
        let db_revoker = Db::open(&conc_path).unwrap();
        db_revoker
            .insert_agent_message(&AgentMessage {
                id: "msg_conc_rev".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: conc_s.clone(),
                subject: "Conc revoke".into(),
                body: "b".into(),
                thread_id: "thr_conc_rev".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_old.clone(),
            })
            .unwrap();
        let conc_ck = crate::config::canonical_repo_key(&conc_s);
        assert!(
            db_revoker
                .insert_spawned_session_if_no_active_conflict(
                    &SpawnedSession {
                        id: "ses_conc_rev".into(),
                        target_provider: "codex".into(),
                        requested_by: "claude".into(),
                        model: None,
                        repo_path: conc_s.clone(),
                        project: "ConcRevokeRepo".into(),
                        title: "Conc".into(),
                        prompt: "p".into(),
                        mode: "antigravity_queue".into(),
                        status: "queued".into(),
                        external_session_id: None,
                        output_summary: None,
                        error: None,
                        created_at: t_old,
                        started_at: None,
                        finished_at: None,
                        delivered_msg_ids: vec!["msg_conc_rev".into()],
                        delivery_trusted: true,
                    },
                    &conc_ck,
                )
                .unwrap()
        );
        let tok_conc = claim_queued_session(&db_revoker, "ses_conc_rev");
        let bar = std::sync::Arc::new(std::sync::Barrier::new(4));
        std::thread::scope(|s| {
            let mut hs = Vec::new();
            for _ in 0..3 {
                let p = conc_path.clone();
                let b = bar.clone();
                hs.push(s.spawn(move || {
                    b.wait();
                    let _ = Db::open(&p).expect("Concurrent Db::open during revocation MUST succeed");
                }));
            }
            let b_rev = bar.clone();
            let tx_rev = tx.clone();
            hs.push(s.spawn(move || {
                b_rev.wait();
                ack_spawned_session(
                    &db_revoker,
                    &tx_rev,
                    "ses_conc_rev",
                    AckSpawnedSessionReq {
                        status: "failed".into(),
                        external_session_id: None,
                        output_summary: None,
                        error: Some("concurrent revoke".into()),
                        claim_token: Some(tok_conc),
                    },
                )
                .expect("Concurrent revocation during Db::open MUST succeed");
            }));
            for h in hs {
                h.join().unwrap();
            }
        });
        // L41-03: Inspect RAW SQLite state IMMEDIATELY after worker threads finish — BEFORE any
        // `Db::open()` migration reconciliation can hide intermediate corruption!
        {
            let raw = rusqlite::Connection::open(&conc_path).unwrap();
            let left_raw: i64 = raw
                .query_row(
                    "SELECT COUNT(*) FROM message_deliveries WHERE msg_id = 'msg_conc_rev'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                left_raw, 0,
                "L41-03: Raw SQLite immediately after concurrent open+revoke MUST have 0 stale delivery rows!"
            );
        }
        // Then reopen through `Db::open()` and assert the invariant a second time!
        let _db_final = Db::open(&conc_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&conc_path).unwrap();
            let left: i64 = raw
                .query_row(
                    "SELECT COUNT(*) FROM message_deliveries WHERE msg_id = 'msg_conc_rev'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                left, 0,
                "L40-03: Interleaved `Db::open()` + revocation MUST never leave resurrected `message_deliveries`!"
            );
        }

        drop(db1_reopened);
        drop(db2);
        drop(db3);
        drop(db4_reopened);
        drop(db_m1);
        drop(db_m3_rec);
        drop(db_reply_only);
        drop(_db_final);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn cycle42_h41_01_04_m41_01_05_l41_01_03_hardening_suite() {
        let base = std::env::temp_dir().join(format!(
            "eq_c42_{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&base).unwrap();
        let (tx, _) = broadcast::channel(64);
        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        cfg.providers.claude_bin = "__nonexistent_claude_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);

        // -----------------------------------------------------------------------
        // P0-1 & P0-2 (H41-01 + H41-02):
        // - Unauthenticated ordinary (`None`), `Progress`, and `Blocked` replies CANNOT
        //   acknowledge reserved `antigravity_queue` missions (immediate OR sweep)!
        // - Ordinary same-project `ProjectFallback` reply (different/no thread ID) CANNOT
        //   consume EITHER a `queued` OR a `dispatched_to_app` reserved Relay mission!
        // - Literal `[falha]` is classified as synthetic in Rust!
        // -----------------------------------------------------------------------
        assert!(is_synthetic_dispatch_subject("[falha]"));
        assert!(is_synthetic_dispatch_subject("  [FALHA] "));
        assert!(is_synthetic_dispatch_subject("prefix [Auto-Wake] example"));

        let repo_p0 = base.join("RepoP0");
        std::fs::create_dir_all(&repo_p0).unwrap();
        init_mock_git_repo(&repo_p0);
        let repo_p0_s = repo_p0.to_string_lossy().to_string();
        let _ = set_auto_wake_enabled(true);
        let db_p0 = Db::open(&base.join("p0.db")).unwrap();
        db_p0.record_known_checkout(&repo_p0_s, Some("RepoP0")).unwrap();
        let t_src = (Utc::now() - chrono::Duration::minutes(12)).to_rfc3339();
        db_p0
            .insert_agent_message(&AgentMessage {
                id: "msg_p0_queued".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: repo_p0_s.clone(),
                subject: "Queued mission".into(),
                body: "Must stay unread against project fallback!".into(),
                thread_id: "thr_p0_q".into(),
                kind: crate::db::AgentMessageKind::Coordination,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_src.clone(),
            })
            .unwrap();
        run_watchdog_patrol_once(&db_p0, &cfg, &engine, &tx).await;
        let sess_p0_q = db_p0.list_spawned_sessions(5).unwrap().remove(0);
        assert_eq!(sess_p0_q.status, "queued");

        // P0-2a: Ordinary same-project reply (unrelated thread) while session is `queued`!
        let _ = crate::orchestrator::send_agent_message(
            &db_p0,
            &tx,
            crate::orchestrator::SendAgentMsgReq {
                from_provider: "codex".into(),
                to_provider: "claude".into(),
                project: Some(repo_p0_s.clone()),
                subject: "Unrelated same-project chat".into(),
                body: "Should NOT consume queued Relay mission".into(),
                thread_id: Some("thr_unrelated_chat".into()),
                kind: None,
                session_outcome: None,
                session_claim_token: None,
            },
        )
        .unwrap();
        let _ = sweep_replied_peer_messages(&db_p0);
        let q_unread: Vec<String> = db_p0
            .list_agent_messages(Some("codex"), true, 20)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(
            q_unread.contains(&"msg_p0_queued".to_string()),
            "H41-02 (P0-2): Ordinary ProjectFallback reply MUST NOT consume a queued reserved mission!"
        );

        // Claim & dispatch `sess_p0_q`
        let tok_p0 = claim_queued_session(&db_p0, &sess_p0_q.id);
        let _ = ack_spawned_session(
            &db_p0,
            &tx,
            &sess_p0_q.id,
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: Some("conv_p0".into()),
                output_summary: None,
                error: None,
                claim_token: Some(tok_p0.clone()),
            },
        )
        .unwrap();

        // P0-1: Unauthenticated ordinary (`None`), `Progress`, and `Blocked` replies on `sess_p0_q.id`!
        for (subj, outcome) in [
            ("Unauth ordinary reply", None),
            ("Unauth progress reply", Some(crate::db::AgentMessageOutcome::Progress)),
            ("Unauth blocked reply", Some(crate::db::AgentMessageOutcome::Blocked)),
        ] {
            let _ = crate::orchestrator::send_agent_message(
                &db_p0,
                &tx,
                crate::orchestrator::SendAgentMsgReq {
                    from_provider: "codex".into(),
                    to_provider: "claude".into(),
                    project: Some(repo_p0_s.clone()),
                    subject: subj.into(),
                    body: "Spoofed without claim token".into(),
                    thread_id: Some(sess_p0_q.id.clone()),
                    kind: None,
                    session_outcome: outcome,
                    session_claim_token: None,
                },
            )
            .unwrap();
        }
        // P0-2b: Another ordinary ProjectFallback reply while `sess_p0_q` is dispatched!
        let _ = crate::orchestrator::send_agent_message(
            &db_p0,
            &tx,
            crate::orchestrator::SendAgentMsgReq {
                from_provider: "codex".into(),
                to_provider: "claude".into(),
                project: Some(repo_p0_s.clone()),
                subject: "Another unrelated chat".into(),
                body: "Must NOT consume dispatched Relay mission".into(),
                thread_id: None,
                kind: None,
                session_outcome: None,
                session_claim_token: None,
            },
        )
        .unwrap();
        let _ = sweep_replied_peer_messages(&db_p0);
        let still_unread_p0: Vec<String> = db_p0
            .list_agent_messages(Some("codex"), true, 20)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(
            still_unread_p0.contains(&"msg_p0_queued".to_string()),
            "H41-01 + H41-02: Unauthenticated ordinary/progress/blocked & ProjectFallback replies MUST NOT ack reserved Relay mission!"
        );

        // -----------------------------------------------------------------------
        // P0-3 (H41-03): Verified failure -> source marked `read` -> explicit rearm
        // -> old failure reply does NOT re-ack -> reopen -> Watchdog dispatches fresh session!
        // (Even when original `created_at` is >5 hours old!)
        // -----------------------------------------------------------------------
        let _ = crate::orchestrator::send_agent_message(
            &db_p0,
            &tx,
            crate::orchestrator::SendAgentMsgReq {
                from_provider: "codex".into(),
                to_provider: "claude".into(),
                project: Some(repo_p0_s.clone()),
                subject: "Verified failure report".into(),
                body: "Task crashed after handoff".into(),
                thread_id: Some(sess_p0_q.id.clone()),
                kind: None,
                session_outcome: Some(crate::db::AgentMessageOutcome::Failed),
                session_claim_token: Some(tok_p0.clone()),
            },
        )
        .unwrap();
        // Verify source message was legitimately marked `read` by the verified failure reply
        let unread_after_fail: Vec<String> = db_p0
            .list_agent_messages(Some("codex"), true, 20)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(
            !unread_after_fail.contains(&"msg_p0_queued".to_string()),
            "P0-3 setup: Verified failure reply legitimately marked source mission read"
        );
        // Backdate original `created_at` to 5 hours ago + backdate codex activity so Watchdog isn't busy
        {
            let raw = rusqlite::Connection::open(&base.join("p0.db")).unwrap();
            let t_5h = (Utc::now() - chrono::Duration::hours(5)).to_rfc3339();
            let t_5h_ns = crate::db::parse_rfc3339_utc_nanos(&t_5h).unwrap();
            let t_12m = (Utc::now() - chrono::Duration::minutes(12)).to_rfc3339();
            raw.execute(
                "UPDATE agent_messages SET created_at = ?1, created_at_ns = ?2 WHERE id = 'msg_p0_queued'",
                rusqlite::params![t_5h, t_5h_ns],
            )
            .unwrap();
            raw.execute(
                "UPDATE agent_messages SET created_at = ?1 WHERE LOWER(from_provider) = 'codex'",
                rusqlite::params![t_12m],
            )
            .unwrap();
            raw.execute(
                "UPDATE events SET created_at = ?1 WHERE LOWER(provider) = 'codex'",
                rusqlite::params![t_12m],
            )
            .unwrap();
        }
        assert!(
            rearm_message_delivery_and_clear_watchdog(&db_p0, &tx, "msg_p0_queued").unwrap(),
            "H41-03: Explicit rearm MUST succeed on failed_after_handoff delivery"
        );
        // Reopen DB (migration must NOT resurrect) + run sweep (old failure reply must NOT re-ack!)
        drop(db_p0);
        let db_p0_reopened = Db::open(&base.join("p0.db")).unwrap();
        let _ = sweep_replied_peer_messages(&db_p0_reopened);
        let unread_after_rearm: Vec<String> = db_p0_reopened
            .list_agent_messages(Some("codex"), true, 20)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(
            unread_after_rearm.contains(&"msg_p0_queued".to_string()),
            "H41-03: Explicitly rearmed mission MUST be restored to unread and NOT re-consumed by historical replies!"
        );
        run_watchdog_patrol_once(&db_p0_reopened, &cfg, &engine, &tx).await;
        let spawns_p0 = db_p0_reopened.list_spawned_sessions(10).unwrap();
        assert_eq!(
            spawns_p0.len(),
            2,
            "H41-03 (P0-3): Watchdog MUST dispatch a fresh session for rearmed >5h-old mission!"
        );
        assert!(
            spawns_p0.iter().any(|s| s.id != sess_p0_q.id && s.delivered_msg_ids.contains(&"msg_p0_queued".to_string())),
            "H41-03: Fresh Watchdog dispatch must own msg_p0_queued"
        );

        // -----------------------------------------------------------------------
        // P0-4 (H41-04): Historical multi-session ownership (Cycle 40 upgrade fixture)
        // Session A failed & retained M in delivered_msg_ids; Session B later owned M & failed;
        // Cycle 42 rearm(M) -> reopen -> NEITHER A NOR B resurrects M!
        // -----------------------------------------------------------------------
        let p04_path = base.join("p04_multi_owner.db");
        let db_p04 = Db::open(&p04_path).unwrap();
        let repo_p04 = base.join("RepoP04");
        std::fs::create_dir_all(&repo_p04).unwrap();
        let repo_p04_s = repo_p04.to_string_lossy().to_string();
        let (ck_p04, _) = crate::config::snapshot_checkout_identity_strict(&repo_p04_s).unwrap();
        let t_a = (Utc::now() - chrono::Duration::minutes(30)).to_rfc3339();
        let t_b = (Utc::now() - chrono::Duration::minutes(15)).to_rfc3339();
        let t_a_ns = crate::db::parse_rfc3339_utc_nanos(&t_a).unwrap();
        let t_b_ns = crate::db::parse_rfc3339_utc_nanos(&t_b).unwrap();
        db_p04
            .insert_agent_message(&AgentMessage {
                id: "msg_multi_own".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: repo_p04_s.clone(),
                subject: "Multi-owner mission".into(),
                body: "Owned by A then B".into(),
                thread_id: "thr_mo".into(),
                kind: crate::db::AgentMessageKind::Coordination,
                session_outcome: None,
                status: "read".into(),
                created_at: t_a.clone(),
            })
            .unwrap();
        {
            let raw = rusqlite::Connection::open(&p04_path).unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt,
                 mode, status, external_session_id, created_at, started_at, finished_at, delivered_msg_ids,
                 delivery_trusted, checkout_canon_key, checkout_requires_git, created_at_ns, execution_started)
                 VALUES ('ses_hist_a', 'codex', 'claude', ?1, 'RepoP04', 'Hist A', 'p', 'antigravity_queue', 'failed',
                 'conv_a', ?2, ?2, ?2, '[\"msg_multi_own\"]', 1, ?3, 0, ?4, 1)",
                rusqlite::params![repo_p04_s, t_a, ck_p04, t_a_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt,
                 mode, status, external_session_id, created_at, started_at, finished_at, delivered_msg_ids,
                 delivery_trusted, checkout_canon_key, checkout_requires_git, created_at_ns, execution_started)
                 VALUES ('ses_hist_b', 'codex', 'claude', ?1, 'RepoP04', 'Hist B', 'p', 'antigravity_queue', 'failed',
                 'conv_b', ?2, ?2, ?2, '[\"msg_multi_own\"]', 1, ?3, 0, ?4, 1)",
                rusqlite::params![repo_p04_s, t_b, ck_p04, t_b_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_deliveries (msg_id, session_id, status, updated_at)
                 VALUES ('msg_multi_own', 'ses_hist_b', 'failed_after_handoff', ?1)",
                rusqlite::params![t_b],
            )
            .unwrap();
        }
        assert!(rearm_message_delivery_and_clear_watchdog(&db_p04, &tx, "msg_multi_own").unwrap());
        drop(db_p04);
        let db_p04_reopened = Db::open(&p04_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&p04_path).unwrap();
            let resurrected: i64 = raw
                .query_row(
                    "SELECT COUNT(*) FROM message_deliveries WHERE msg_id = 'msg_multi_own'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                resurrected, 0,
                "H41-04 (P0-4): Historical Session A MUST NOT resurrect rearmed msg_multi_own on reopen!"
            );
        }

        // -----------------------------------------------------------------------
        // P1-1 (M41-01): Cross-alias pagination with 502 equal-nanosecond replies
        // (501 `codex -> claude` + 1 `openai -> claude`) returns ALL 502 unique IDs!
        // -----------------------------------------------------------------------
        let p11_path = base.join("p11_alias_page.db");
        let db_p11 = Db::open(&p11_path).unwrap();
        let eq_ts = Utc::now().to_rfc3339();
        let eq_ns = crate::db::parse_rfc3339_utc_nanos(&eq_ts).unwrap();
        {
            let mut raw = rusqlite::Connection::open(&p11_path).unwrap();
            let rtx = raw.transaction().unwrap();
            for i in 0..501usize {
                rtx.execute(
                    "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, checkout_state)
                     VALUES (?1, 'codex', 'claude', 'AliasProj', 'reply', 'b', 'thr', 'note', 'unread', ?2, ?3, 'alias')",
                    rusqlite::params![format!("m{:04}", i + 1), eq_ts, eq_ns],
                )
                .unwrap();
            }
            rtx.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, checkout_state)
                 VALUES ('m0000', 'openai', 'claude', 'AliasProj', 'reply', 'b', 'thr', 'note', 'unread', ?1, ?2, 'alias')",
                rusqlite::params![eq_ts, eq_ns],
            )
            .unwrap();
            rtx.commit().unwrap();
        }
        let mut collected_ids: Vec<String> = Vec::new();
        let mut cur_opt: Option<(i64, String)> = None;
        loop {
            let c_ref = cur_opt.as_ref().map(|(ns, id)| (*ns, id.as_str()));
            let (pg, nxt) = db_p11
                .list_targeted_peer_replies_for_pair_page("codex", "claude", eq_ns, c_ref, 500)
                .unwrap();
            for r in pg {
                collected_ids.push(r.id);
            }
            if nxt.is_none() {
                break;
            }
            cur_opt = nxt;
        }
        let unique_ids: HashSet<String> = collected_ids.iter().cloned().collect();
        assert_eq!(
            collected_ids.len(),
            502,
            "M41-01 (P1-1): Must return all 502 replies with 0 duplicates"
        );
        assert_eq!(
            unique_ids.len(),
            502,
            "M41-01 (P1-1): Every single reply ID (including m0001 across alias boundary) must appear once!"
        );
        assert!(unique_ids.contains("m0000") && unique_ids.contains("m0001") && unique_ids.contains("m0501"));

        // -----------------------------------------------------------------------
        // P1-2 (M41-02): >10,000 persistent unrelated unread rows MUST NOT starve
        // an eligible mission at #10,051, AND `prefix [Auto-Wake] example` is filtered in SQL!
        // -----------------------------------------------------------------------
        let p12_path = base.join("p12_unbounded.db");
        let db_p12 = Db::open(&p12_path).unwrap();
        let t_base_ns = crate::db::parse_rfc3339_utc_nanos("2026-12-18T01:00:00Z").unwrap();
        let t_wanted = "2026-12-18T02:00:00Z";
        let t_wanted_ns = crate::db::parse_rfc3339_utc_nanos(t_wanted).unwrap();
        let t_reply = "2026-12-18T02:05:00Z";
        let t_reply_ns = crate::db::parse_rfc3339_utc_nanos(t_reply).unwrap();
        {
            let mut raw = rusqlite::Connection::open(&p12_path).unwrap();
            let rtx = raw.transaction().unwrap();
            // Insert 10,050 unrelated unread peer messages (earlier timestamps) + 1 mid-subject [Auto-Wake]
            for i in 0..10_050i64 {
                rtx.execute(
                    "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, checkout_state)
                     VALUES (?1, 'claude', 'gemini', 'NoiseProj', 'unrelated', 'b', 'thr_n', 'note', 'unread', '2026-12-18T01:00:00Z', ?2, 'alias')",
                    rusqlite::params![format!("noise_{i:05}"), t_base_ns + i],
                )
                .unwrap();
            }
            rtx.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, checkout_state)
                 VALUES ('syn_mid_aw', 'claude', 'codex', 'WantedProj', 'prefix [Auto-Wake] example', 'b', 'thr_s', 'note', 'unread', '2026-12-18T01:30:00Z', ?1, 'alias')",
                rusqlite::params![t_base_ns + 20_000],
            )
            .unwrap();
            // Eligible target mission at position #10,051!
            rtx.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, checkout_state)
                 VALUES ('msg_10051_wanted', 'claude', 'codex', 'WantedProj', 'Real task', 'b', 'thr_w', 'note', 'unread', ?1, ?2, 'alias')",
                rusqlite::params![t_wanted, t_wanted_ns],
            )
            .unwrap();
            // Valid reply from codex -> claude on WantedProj
            rtx.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, checkout_state)
                 VALUES ('rep_10051', 'codex', 'claude', 'WantedProj', 'Done', 'b', 'thr_r', 'note', 'unread', ?1, ?2, 'alias')",
                rusqlite::params![t_reply, t_reply_ns],
            )
            .unwrap();
            rtx.commit().unwrap();
        }
        // Verify SQL filter excludes `prefix [Auto-Wake] example` identically to Rust!
        let pg_check = db_p12.list_unread_for_sweep_page(None, 20000).unwrap();
        assert!(
            !pg_check.iter().any(|m| m.id == "syn_mid_aw"),
            "M41-02: SQL unread filter MUST exclude mid-subject `[Auto-Wake]` identically to Rust!"
        );
        let healed_10k = sweep_replied_peer_messages(&db_p12);
        assert_eq!(
            healed_10k, 1,
            "M41-02 (P1-2): Sweep MUST paginate past 10,050 unrelated rows and ack msg_10051_wanted!"
        );
        let wanted_status: String = rusqlite::Connection::open(&p12_path)
            .unwrap()
            .query_row(
                "SELECT status FROM agent_messages WHERE id = 'msg_10051_wanted'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(wanted_status, "read");

        // -----------------------------------------------------------------------
        // P1-4 (M41-05): Cycle 39 -> Cycle 40 (erroneous legacy_unclaimed=1) -> Cycle 42 upgrade
        // MUST withhold unauthenticated exemption (`legacy_unclaimed_verified = 0`) and surface
        // `unverified_legacy_sessions` (and revoke provably post-C38 rows)!
        // -----------------------------------------------------------------------
        let c40_upg_path = base.join("c40_upgrade.db");
        let repo_upg = base.join("RepoC40Upg");
        std::fs::create_dir_all(&repo_upg).unwrap();
        let repo_upg_s = repo_upg.to_string_lossy().to_string();
        let (ck_upg, _) = crate::config::snapshot_checkout_identity_strict(&repo_upg_s).unwrap();
        let t_upg = (Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
        let t_upg_ns = crate::db::parse_rfc3339_utc_nanos(&t_upg).unwrap();
        {
            // Simulate a Cycle 40 schema (has `claim_token` AND `legacy_unclaimed`, lacks `legacy_unclaimed_verified`)
            let raw = rusqlite::Connection::open(&c40_upg_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE spawned_sessions (
                    id TEXT PRIMARY KEY, target_provider TEXT NOT NULL, requested_by TEXT NOT NULL,
                    model TEXT, repo_path TEXT NOT NULL, project TEXT NOT NULL DEFAULT 'global',
                    title TEXT NOT NULL, prompt TEXT NOT NULL, mode TEXT NOT NULL DEFAULT 'cli_autonomous',
                    status TEXT NOT NULL DEFAULT 'queued', external_session_id TEXT, output_summary TEXT,
                    error TEXT, created_at TEXT NOT NULL, started_at TEXT, finished_at TEXT,
                    delivered_msg_ids TEXT NOT NULL DEFAULT '[]', delivery_trusted INTEGER NOT NULL DEFAULT 0,
                    state_updated_at TEXT, checkout_canon_key TEXT, checkout_requires_git INTEGER,
                    claim_token TEXT, claim_expires_at TEXT, spawn_notification_msg_id TEXT,
                    created_at_ns INTEGER, legacy_unclaimed INTEGER NOT NULL DEFAULT 0
                );",
            )
            .unwrap();
            // Corrupted row that Cycle 40 mistakenly tagged legacy_unclaimed = 1 (without verified provenance!)
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt,
                 mode, status, external_session_id, created_at, started_at, delivered_msg_ids, delivery_trusted,
                 checkout_canon_key, checkout_requires_git, claim_token, created_at_ns, legacy_unclaimed)
                 VALUES ('ses_c40_unver', 'codex', 'claude', ?1, 'RepoC40Upg', 'Unver', 'p', 'antigravity_queue',
                 'dispatched_to_app', 'conv_u', ?2, ?2, '[\"msg_c40_u\"]', 1, ?3, 0, NULL, ?4, 1)",
                rusqlite::params![repo_upg_s, t_upg, ck_upg, t_upg_ns],
            )
            .unwrap();
        }
        let db_c40_upg = Db::open(&c40_upg_path).unwrap();
        let st_upg = get_status(&db_c40_upg, &cfg);
        assert_eq!(
            st_upg.unverified_legacy_sessions, 1,
            "M41-05: Unverified Cycle 40 legacy exemption MUST be surfaced explicitly in MasterRelayStatus!"
        );
        // Unauthenticated inbox completion on `ses_c40_unver` MUST be rejected!
        let completed_unver = db_c40_upg
            .complete_relay_session_on_verified_reply_with_checkout(
                "codex",
                "claude",
                &repo_upg_s,
                None,
                None,
                None,
                None,
                None,
                false,
                "ses_c40_unver",
                Some(crate::db::AgentMessageOutcome::Succeeded),
                "spoofed",
                &Utc::now().to_rfc3339(),
            )
            .unwrap();
        assert!(
            !completed_unver,
            "M41-05 (P1-4): Unverified Cycle 40 legacy_unclaimed row MUST NOT authorize unauthenticated completion!"
        );
        let ack_scope_unver = db_c40_upg
            .classify_session_ack_scope_with_checkout(
                "codex",
                &repo_upg_s,
                None,
                None,
                None,
                None,
                false,
                None,
                Some("ses_c40_unver"),
            )
            .unwrap();
        assert_eq!(
            ack_scope_unver,
            crate::db::SessionAckScope::SuppressFallback,
            "M41-05: Unverified Cycle 40 legacy_unclaimed row MUST NOT authorize unauthenticated ack!"
        );

        // -----------------------------------------------------------------------
        // P2-1 (L41-01 + L41-02):
        // - Zero-row `activate_session_delivery_trust` (`Ok(false)`) leaves `sess.delivery_trusted == false`!
        // - SQL error injection makes `classify_session_ack_scope_with_checkout` return `Err` AND
        //   makes `get_status` surface non-empty `status_errors`!
        // -----------------------------------------------------------------------
        let mut fake_sess = SpawnedSession {
            id: "ses_nonexistent_zero_row".into(),
            target_provider: "codex".into(),
            requested_by: "claude".into(),
            model: None,
            repo_path: repo_p0_s.clone(),
            project: "RepoP0".into(),
            title: "t".into(),
            prompt: "p".into(),
            mode: "cli_autonomous".into(),
            status: "running".into(),
            external_session_id: None,
            output_summary: None,
            error: None,
            created_at: Utc::now().to_rfc3339(),
            started_at: None,
            finished_at: None,
            delivered_msg_ids: vec![],
            delivery_trusted: false,
        };
        activate_delivery_trust_with_retry(&db_p0_reopened, &mut fake_sess);
        assert!(
            !fake_sess.delivery_trusted,
            "L41-02 (P2-1): Zero-row Ok(false) trust activation MUST NOT mark in-memory session delivery_trusted=true!"
        );

        let err_db_path = base.join("sql_err_inject.db");
        let db_err = Db::open(&err_db_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&err_db_path).unwrap();
            raw.execute_batch("DROP TABLE spawned_sessions; DROP TABLE agent_messages; DROP TABLE agent_file_leases;")
                .unwrap();
        }
        assert!(
            db_err
                .classify_session_ack_scope_with_checkout(
                    "codex",
                    &repo_p0_s,
                    None,
                    None,
                    None,
                    None,
                    false,
                    None,
                    Some("ses_anything"),
                )
                .is_err(),
            "L41-01 (P2-1): classify_session_ack_scope_with_checkout MUST propagate SQL errors!"
        );
        let err_status = get_status(&db_err, &cfg);
        assert!(
            err_status.status_errors.len() >= 4,
            "L41-01 (P2-1): get_status MUST surface SQL errors in status_errors instead of disguising them as 0! Got: {:?}",
            err_status.status_errors
        );

        drop(db_p0_reopened);
        drop(db_p04_reopened);
        drop(db_p11);
        drop(db_p12);
        drop(db_c40_upg);
        drop(db_err);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Cycle 43 hardening regression suite covering all 10 findings from Cycle 42 Codex audit:
    /// - H42-01: `mark_agent_message_status_authorized` / `mark_agent_message_status` MUST protect
    ///   reserved `message_deliveries` against unauthenticated REST/MCP consumption and `unread` drift
    /// - H42-02: Real Cycle 41 predecessor schema (with `message_delivery_rearms` tombstone, lacking
    ///   `rearmed_at_ns`/`rearm_after_rowid`/`delivery_generation`) upgrades cleanly, reconciles
    ///   `agent_messages` recovery floor & restores `'unread'`, and prevents historical reply re-ack
    /// - H42-03: Real Cycle 41 predecessor schema where historical session A still holds `["M"]` while
    ///   session B holds a rearm tombstone strips `"M"` from A during migration AND live
    ///   `(msg_id, session_id, delivery_generation)` ownership check in `UPDATE` blocks stale acks
    /// - M42-01: `sweep_replied_peer_messages` filters `m.rowid > floor_rowid` BEFORE collapsing
    ///   equal-timestamp candidates (`rowid=2, id="z"` ineligible; `rowid=3, id="a"` eligible -> acked!)
    /// - M42-02: SQLite `equinox_is_synthetic_subject` UDF matches Rust `is_synthetic_dispatch_subject`
    ///   for `\t[falha]\n` and `\u{00A0}[spawn]` in BOTH unread and reply sweep queries
    /// - M42-05: Monotonic `delivery_generation` preserves post-rearm `message_deliveries` across
    ///   reopen/migration even when the new session has identical OR rolled-back `created_at_ns`
    /// - L42-01: `list_active_leases` propagates prune SQL errors instead of discarding them, and
    ///   `get_status` surfaces `expiring_soon_leases` in `status_errors`
    /// - L42-02: Real Cycle 40 upgrade with earlier claimed session revokes corrupted `legacy_unclaimed`,
    ///   and unverified `legacy_unclaimed` blocks `ack_spawned_session` (`ClaimConflict`)
    #[tokio::test]
    async fn cycle43_h42_01_03_m42_01_05_l42_01_02_hardening_suite() {
        use rusqlite::OptionalExtension;
        let base = std::env::temp_dir().join(format!(
            "equinox_c43_hardening_{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let (tx, _rx) = broadcast::channel::<String>(16);
        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        cfg.providers.claude_bin = "__nonexistent_claude_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let _ = set_auto_wake_enabled(true);

        // -----------------------------------------------------------------------
        // H42-01: Protected `message_deliveries` vs REST/MCP `mark_agent_message_status*`
        // -----------------------------------------------------------------------
        let h4201_path = base.join("h4201_protect.db");
        let repo_h1 = base.join("RepoH4201");
        std::fs::create_dir_all(&repo_h1).unwrap();
        init_mock_git_repo(&repo_h1);
        let repo_h1_s = repo_h1.to_string_lossy().to_string();
        let db_h1 = Db::open(&h4201_path).unwrap();
        db_h1.record_known_checkout(&repo_h1_s, Some("RepoH4201")).unwrap();
        let t_now = (Utc::now() - chrono::Duration::minutes(12)).to_rfc3339();
        // 1) Non-reserved plain inbox note CAN be marked read without a token
        db_h1
            .insert_agent_message(&crate::db::AgentMessage {
                id: "msg_plain_note".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: "RepoH4201".into(),
                subject: "Plain note".into(),
                body: "No relay reservation".into(),
                thread_id: "thr_plain".into(),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_now.clone(),
            })
            .unwrap();
        assert_eq!(
            db_h1
                .mark_agent_message_status_authorized("msg_plain_note", "read", None)
                .unwrap(),
            crate::db::MarkMessageStatusOutcome::Updated
        );
        // 2) Reserved `antigravity_queue` mission (`queued` and then `dispatched_to_app`)
        db_h1
            .insert_agent_message(&crate::db::AgentMessage {
                id: "msg_reserved_h1".into(),
                from_provider: "claude".into(),
                to_provider: "codex".into(),
                project: repo_h1_s.clone(),
                subject: "Reserved task".into(),
                body: "Protected by relay".into(),
                thread_id: "thr_h1".into(),
                kind: crate::db::AgentMessageKind::Coordination,
                session_outcome: None,
                status: "unread".into(),
                created_at: t_now.clone(),
            })
            .unwrap();
        run_watchdog_patrol_once(&db_h1, &cfg, &engine, &tx).await;
        let sess_h1 = db_h1.list_spawned_sessions(5).unwrap().remove(0);
        assert_eq!(sess_h1.status, "queued");
        // While `queued`, unauthenticated mark_read MUST return ProtectedDeliveryConflict!
        assert!(matches!(
            db_h1
                .mark_agent_message_status_authorized("msg_reserved_h1", "read", None)
                .unwrap(),
            crate::db::MarkMessageStatusOutcome::ProtectedDeliveryConflict(_)
        ));
        assert!(
            !db_h1.mark_agent_message_status("msg_reserved_h1", "read").unwrap(),
            "H42-01: Unauthenticated mark_agent_message_status MUST NOT consume queued reservation"
        );
        // Claim & dispatch `sess_h1`
        let tok_h1 = claim_queued_session(&db_h1, &sess_h1.id);
        let _ = ack_spawned_session(
            &db_h1,
            &tx,
            &sess_h1.id,
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: Some("conv_h1".into()),
                output_summary: None,
                error: None,
                claim_token: Some(tok_h1.clone()),
            },
        )
        .unwrap();
        // While `dispatched_to_app`, missing OR wrong token MUST return ProtectedDeliveryConflict!
        assert!(matches!(
            db_h1
                .mark_agent_message_status_authorized("msg_reserved_h1", "read", None)
                .unwrap(),
            crate::db::MarkMessageStatusOutcome::ProtectedDeliveryConflict(_)
        ));
        assert!(matches!(
            db_h1
                .mark_agent_message_status_authorized("msg_reserved_h1", "read", Some("clm_wrong"))
                .unwrap(),
            crate::db::MarkMessageStatusOutcome::ProtectedDeliveryConflict(_)
        ));
        // Valid collector token on active dispatched relay succeeds!
        assert_eq!(
            db_h1
                .mark_agent_message_status_authorized("msg_reserved_h1", "read", Some(&tok_h1))
                .unwrap(),
            crate::db::MarkMessageStatusOutcome::Updated
        );
        // Trying to revert a reserved delivery to `unread` without `/rearm` MUST return conflict!
        assert!(matches!(
            db_h1
                .mark_agent_message_status_authorized("msg_reserved_h1", "unread", Some(&tok_h1))
                .unwrap(),
            crate::db::MarkMessageStatusOutcome::ProtectedDeliveryConflict(_)
        ));

        // -----------------------------------------------------------------------
        // H42-02 + H42-03: Real Cycle 41 predecessor schema upgrade!
        // - Cycle 41 lacked `rearmed_at_ns`, `rearm_after_rowid`, `delivery_generation` on
        //   `agent_messages`, lacked `delivered_msg_generations` on `spawned_sessions`, and lacked
        //   `delivery_generation` on `message_deliveries`.
        // - Historical failed session A still holds `["msg_c41_rearm"]` (`delivery_trusted=1`).
        // - Session B was rearmed in Cycle 41 (`message_delivery_rearms` tombstone only), and
        //   historical reply R already caused Cycle 41 sweep to flip `msg_c41_rearm` to `'read'`.
        // - Reopening via `Db::open()` MUST:
        //   1) Restore `msg_c41_rearm` to `'unread'` with `rearmed_at_ns`, `rearm_after_rowid`,
        //      and `delivery_generation >= 1` (`H42-02`)
        //   2) Strip `"msg_c41_rearm"` from historical session A's `delivered_msg_ids` and clear
        //      `A.delivery_trusted = 0` (`H42-03`)
        //   3) Prevent historical reply R from re-acking `msg_c41_rearm` on sweep (`H42-02`)!
        // -----------------------------------------------------------------------
        let c41_path = base.join("c41_predecessor.db");
        let repo_c41 = base.join("RepoC41");
        std::fs::create_dir_all(&repo_c41).unwrap();
        let repo_c41_s = repo_c41.to_string_lossy().to_string();
        let (ck_c41, _) = crate::config::snapshot_checkout_identity_strict(&repo_c41_s).unwrap();
        let t_m_dt = Utc::now() - chrono::Duration::minutes(20);
        let t_m = t_m_dt.to_rfc3339();
        let t_m_ns = crate::db::parse_rfc3339_utc_nanos(&t_m).unwrap();
        let t_a = (t_m_dt + chrono::Duration::minutes(1)).to_rfc3339();
        let t_a_ns = crate::db::parse_rfc3339_utc_nanos(&t_a).unwrap();
        let t_r = (t_m_dt + chrono::Duration::minutes(2)).to_rfc3339();
        let t_r_ns = crate::db::parse_rfc3339_utc_nanos(&t_r).unwrap();
        let t_b = (t_m_dt + chrono::Duration::minutes(3)).to_rfc3339();
        let t_b_ns = crate::db::parse_rfc3339_utc_nanos(&t_b).unwrap();
        let t_rearm = (t_m_dt + chrono::Duration::minutes(4)).to_rfc3339();
        let t_stale_reply = (t_m_dt + chrono::Duration::minutes(25)).to_rfc3339();
        let t_rollback_iso = (t_m_dt + chrono::Duration::seconds(235)).to_rfc3339();
        {
            // Exact real post-migration Cycle 41 schema from `fb652bc:src/db.rs` (includes
            // `agent_messages.execution_verified` AND `spawned_sessions.execution_started`;
            // NO `legacy_unclaimed_verified`, `rearmed_at_ns`, `rearm_after_rowid`,
            // `delivery_generation`, or `delivered_msg_generations`!)
            let raw = rusqlite::Connection::open(&c41_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE agent_messages (
                    id TEXT PRIMARY KEY, from_provider TEXT NOT NULL, to_provider TEXT NOT NULL,
                    project TEXT NOT NULL DEFAULT 'global', subject TEXT NOT NULL, body TEXT NOT NULL,
                    thread_id TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'note',
                    session_outcome TEXT, status TEXT NOT NULL DEFAULT 'unread', created_at TEXT NOT NULL,
                    checkout_canon_key TEXT, checkout_requires_git INTEGER,
                    checkout_state TEXT, created_at_ns INTEGER,
                    execution_verified INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE spawned_sessions (
                    id TEXT PRIMARY KEY, target_provider TEXT NOT NULL, requested_by TEXT NOT NULL,
                    model TEXT, repo_path TEXT NOT NULL, project TEXT NOT NULL DEFAULT 'global',
                    title TEXT NOT NULL, prompt TEXT NOT NULL, mode TEXT NOT NULL DEFAULT 'cli_autonomous',
                    status TEXT NOT NULL DEFAULT 'queued', external_session_id TEXT, output_summary TEXT,
                    error TEXT, created_at TEXT NOT NULL, started_at TEXT, finished_at TEXT,
                    delivered_msg_ids TEXT NOT NULL DEFAULT '[]', delivery_trusted INTEGER NOT NULL DEFAULT 0,
                    state_updated_at TEXT, checkout_canon_key TEXT, checkout_requires_git INTEGER,
                    claim_token TEXT, claim_expires_at TEXT, spawn_notification_msg_id TEXT,
                    created_at_ns INTEGER, legacy_unclaimed INTEGER NOT NULL DEFAULT 0,
                    execution_started INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE message_deliveries (
                    msg_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'active',
                    updated_at TEXT NOT NULL
                );
                CREATE TABLE message_delivery_rearms (
                    msg_id TEXT NOT NULL, session_id TEXT NOT NULL, rearmed_at TEXT NOT NULL,
                    PRIMARY KEY (msg_id, session_id)
                );",
            )
            .unwrap();
            // Mission M prematurely flipped to `'read'` by Cycle 41 sweep after Cycle 41 rearm!
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_canon_key, checkout_requires_git, checkout_state, created_at_ns, execution_verified)
                 VALUES ('msg_c41_rearm', 'claude', 'codex', ?1, 'C41 mission', 'body', 'thr_c41', 'coordination', 'read', ?2, ?3, 0, 'resolved', ?4, 0)",
                rusqlite::params![repo_c41_s, t_m, ck_c41, t_m_ns],
            )
            .unwrap();
            // Historical same-project reply R before the rearm
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_canon_key, checkout_requires_git, checkout_state, created_at_ns, execution_verified)
                 VALUES ('rep_c41_old', 'codex', 'claude', ?1, 'Old reply', 'body', 'thr_other', 'note', 'unread', ?2, ?3, 0, 'resolved', ?4, 0)",
                rusqlite::params![repo_c41_s, t_r, ck_c41, t_r_ns],
            )
            .unwrap();
            // Historical failed session A (`execution_started = 1`) still retaining `["msg_c41_rearm"]` and `delivery_trusted = 1`!
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, external_session_id, created_at, started_at, finished_at, delivered_msg_ids, delivery_trusted, checkout_canon_key, checkout_requires_git, claim_token, created_at_ns, execution_started)
                 VALUES ('ses_c41_hist_a', 'codex', 'claude', ?1, 'RepoC41', 'Hist A', 'p', 'antigravity_queue', 'failed', 'conv_a', ?2, ?2, ?2, '[\"msg_c41_rearm\"]', 1, ?3, 0, 'clm_a', ?4, 1)",
                rusqlite::params![repo_c41_s, t_a, ck_c41, t_a_ns],
            )
            .unwrap();
            // Session B (`execution_started = 0`) rearmed in Cycle 41
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, external_session_id, created_at, started_at, finished_at, delivered_msg_ids, delivery_trusted, checkout_canon_key, checkout_requires_git, claim_token, created_at_ns, execution_started)
                 VALUES ('ses_c41_rearm_b', 'codex', 'claude', ?1, 'RepoC41', 'Rearm B', 'p', 'antigravity_queue', 'failed', 'conv_b', ?2, ?2, ?2, '[]', 0, ?3, 0, 'clm_b', ?4, 0)",
                rusqlite::params![repo_c41_s, t_b, ck_c41, t_b_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_delivery_rearms (msg_id, session_id, rearmed_at)
                 VALUES ('msg_c41_rearm', 'ses_c41_rearm_b', ?1)",
                rusqlite::params![t_rearm],
            )
            .unwrap();
        }
        let db_c41 = Db::open(&c41_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&c41_path).unwrap();
            let (st_m, r_ns, r_rowid, d_gen): (String, Option<i64>, Option<i64>, i64) = raw
                .query_row(
                    "SELECT status, rearmed_at_ns, rearm_after_rowid, delivery_generation FROM agent_messages WHERE id = 'msg_c41_rearm'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(st_m, "unread", "H42-02: Cycle 41 rearm upgrade MUST restore prematurely consumed mission to unread!");
            assert!(r_ns.is_some(), "H42-02: Upgrade MUST backfill rearmed_at_ns!");
            assert!(r_rowid.unwrap_or(0) >= 2, "H42-02: Upgrade MUST backfill conservative rearm_after_rowid >= rep_c41_old.rowid!");
            assert!(d_gen >= 1, "H42-02: Upgrade MUST bump delivery_generation >= 1!");

            let (a_ids, a_trusted): (String, i64) = raw
                .query_row(
                    "SELECT delivered_msg_ids, delivery_trusted FROM spawned_sessions WHERE id = 'ses_c41_hist_a'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(a_ids, "[]", "H42-03: Migration MUST strip superseded mission from historical session A!");
            assert_eq!(a_trusted, 0, "H42-03: Migration MUST clear delivery_trusted on emptied historical session A!");
        }
        assert_eq!(
            sweep_replied_peer_messages(&db_c41),
            0,
            "H42-02: Historical pre-rearm reply MUST NOT re-ack upgraded Cycle 41 rearmed mission!"
        );

        // H42-03 live defense-in-depth: even if stale session A were tampered back to hold
        // `["msg_c41_rearm"]` while fresh session C owns generation 1 in `message_deliveries`,
        // `ack_message_if_session_still_trusted_atomic` on session A MUST return false!
        db_c41.record_known_checkout(&repo_c41_s, Some("RepoC41")).unwrap();
        run_watchdog_patrol_once(&db_c41, &cfg, &engine, &tx).await;
        let sess_c = db_c41
            .list_spawned_sessions(10)
            .unwrap()
            .into_iter()
            .find(|s| s.delivered_msg_ids.iter().any(|m| m == "msg_c41_rearm"))
            .expect("Fresh session C should be dispatched for rearmed msg_c41_rearm");
        // M43-05 + H42-03: Insert a REAL, later, verified authorizing reply with exact positional
        // arguments and prove:
        // (1) Negative control — wrong session (`ses_c41_hist_a`, even tampered trusted) -> `false`
        // (2) Negative control — right session (`sess_c`), mismatched generation (`0 != 1`) -> `false`
        // (3) Positive control — right session (`sess_c`) + matching generation (`1 == 1`) -> `true`!
        let t_stale_reply_ns = crate::db::parse_rfc3339_utc_nanos(&t_stale_reply).unwrap();
        {
            let raw = rusqlite::Connection::open(&c41_path).unwrap();
            raw.execute(
                "UPDATE spawned_sessions SET delivered_msg_ids = '[\"msg_c41_rearm\"]', delivery_trusted = 1 WHERE id = 'ses_c41_hist_a'",
                [],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, session_outcome, status, created_at, checkout_canon_key, checkout_requires_git, checkout_state, created_at_ns, execution_verified)
                 VALUES ('rep_stale_a', 'codex', 'claude', ?1, 'Verified reply', 'done', 'ses_c41_hist_a', 'note', 'succeeded', 'unread', ?2, ?3, 0, 'resolved', ?4, 1)",
                rusqlite::params![repo_c41_s, t_stale_reply, ck_c41, t_stale_reply_ns],
            )
            .unwrap();
        }
        let stale_ack = db_c41
            .ack_message_if_session_still_trusted_atomic(
                "msg_c41_rearm",
                "ses_c41_hist_a",
                "rep_stale_a",
                "codex",
                "claude",
                &repo_c41_s,
                Some(&ck_c41),
                Some(false),
                Some("resolved"),
                Some(crate::db::AgentMessageOutcome::Succeeded),
                true,
            )
            .unwrap();
        assert!(
            !stale_ack,
            "M43-05 / H42-03: Stale session A MUST NOT ack msg_c41_rearm owned by session C ({}) in message_deliveries!",
            sess_c.id
        );
        // Claim & dispatch `sess_c` so it becomes genuinely trusted for positive/generation controls!
        let tok_c = claim_queued_session(&db_c41, &sess_c.id);
        let _ = ack_spawned_session(
            &db_c41,
            &tx,
            &sess_c.id,
            AckSpawnedSessionReq {
                status: "dispatched_to_app".into(),
                external_session_id: Some("conv_c".into()),
                output_summary: None,
                error: None,
                claim_token: Some(tok_c),
            },
        )
        .unwrap();
        // Negative control 2: right session (`sess_c`), wrong generation (`0` vs `1`) -> MUST return false!
        {
            let raw = rusqlite::Connection::open(&c41_path).unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, session_outcome, status, created_at, checkout_canon_key, checkout_requires_git, checkout_state, created_at_ns, execution_verified)
                 VALUES ('rep_valid_c', 'codex', 'claude', ?1, 'Valid C reply', 'done', ?2, 'note', 'succeeded', 'unread', ?3, ?4, 0, 'resolved', ?5, 1)",
                rusqlite::params![repo_c41_s, sess_c.id, t_stale_reply, ck_c41, t_stale_reply_ns + 1000],
            )
            .unwrap();
            raw.execute(
                "UPDATE message_deliveries SET delivery_generation = 0 WHERE msg_id = 'msg_c41_rearm'",
                [],
            )
            .unwrap();
        }
        let wrong_gen_ack = db_c41
            .ack_message_if_session_still_trusted_atomic(
                "msg_c41_rearm",
                &sess_c.id,
                "rep_valid_c",
                "codex",
                "claude",
                &repo_c41_s,
                Some(&ck_c41),
                Some(false),
                Some("resolved"),
                Some(crate::db::AgentMessageOutcome::Succeeded),
                true,
            )
            .unwrap();
        assert!(
            !wrong_gen_ack,
            "M43-05 / H42-03: Right session with mismatched delivery_generation (0 != 1) MUST NOT ack!"
        );
        // Positive control: restore matching generation (`1 == 1`) -> MUST return true (then revert to unread for M42-05 check)!
        {
            let raw = rusqlite::Connection::open(&c41_path).unwrap();
            raw.execute(
                "UPDATE message_deliveries SET delivery_generation = 1 WHERE msg_id = 'msg_c41_rearm'",
                [],
            )
            .unwrap();
        }
        let valid_owner_ack = db_c41
            .ack_message_if_session_still_trusted_atomic(
                "msg_c41_rearm",
                &sess_c.id,
                "rep_valid_c",
                "codex",
                "claude",
                &repo_c41_s,
                Some(&ck_c41),
                Some(false),
                Some("resolved"),
                Some(crate::db::AgentMessageOutcome::Succeeded),
                true,
            )
            .unwrap();
        assert!(
            valid_owner_ack,
            "M43-05: Positive control (matching owner session C + matching generation 1 + real verified reply) MUST succeed!"
        );
        {
            let raw = rusqlite::Connection::open(&c41_path).unwrap();
            raw.execute(
                "UPDATE agent_messages SET status = 'unread' WHERE id = 'msg_c41_rearm'",
                [],
            )
            .unwrap();
        }

        // -----------------------------------------------------------------------
        // M42-05: Post-rearm delivery with EQUAL or ROLLED-BACK wall-clock `created_at_ns`
        // MUST be preserved across `Db::open()` via monotonic `delivery_generation`!
        // -----------------------------------------------------------------------
        {
            let raw = rusqlite::Connection::open(&c41_path).unwrap();
            let msg_rearmed_ns: i64 = raw
                .query_row(
                    "SELECT COALESCE(rearmed_at_ns, 0) FROM agent_messages WHERE id = 'msg_c41_rearm'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(msg_rearmed_ns > 0);
            // Roll session C's wall-clock timestamp BACK before `rearmed_at_ns`!
            let rolled_back_ns = msg_rearmed_ns - 5_000_000_000;
            raw.execute(
                "UPDATE spawned_sessions SET created_at_ns = ?2, created_at = ?3 WHERE id = ?1",
                rusqlite::params![sess_c.id, rolled_back_ns, t_rollback_iso],
            )
            .unwrap();
        }
        drop(db_c41);
        let db_c41_reopened = Db::open(&c41_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&c41_path).unwrap();
            let owner_after: Option<(String, i64)> = raw
                .query_row(
                    "SELECT session_id, delivery_generation FROM message_deliveries WHERE msg_id = 'msg_c41_rearm'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .unwrap();
            assert_eq!(
                owner_after,
                Some((sess_c.id.clone(), 1)),
                "M42-05: Post-rearm session with rolled-back wall-clock timestamp MUST keep its generation-1 reservation across reopen!"
            );
        }

        // -----------------------------------------------------------------------
        // M42-01 + M42-02:
        // - M42-01: Equal-timestamp replies (`rowid=2, id="z"` ineligible <= floor=2;
        //   `rowid=3, id="a"` eligible > floor=2) MUST NOT let `"z"` shadow `"a"`!
        // - M42-02: `\t[falha]\n` and `\u{00A0}[spawn]` MUST be filtered in SQLite identically
        //   to Rust `is_synthetic_dispatch_subject` in BOTH unread and reply queries!
        // -----------------------------------------------------------------------
        let m42_path = base.join("m42_sweep_udf.db");
        let db_m42 = Db::open(&m42_path).unwrap();
        let t_m42_msg = "2026-12-18T03:00:00Z";
        let t_m42_msg_ns = crate::db::parse_rfc3339_utc_nanos(t_m42_msg).unwrap();
        let t_m42_rep = "2026-12-18T03:05:00Z";
        let t_m42_rep_ns = crate::db::parse_rfc3339_utc_nanos(t_m42_rep).unwrap();
        {
            let raw = rusqlite::Connection::open(&m42_path).unwrap();
            // rowid=1: rearmed mission with rearm_after_rowid = 2
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, checkout_state, rearmed_at_ns, rearm_after_rowid, delivery_generation)
                 VALUES ('msg_m42_floor', 'claude', 'codex', 'M42Proj', 'Floor test', 'b', 'thr_f', 'note', 'unread', ?1, ?2, 'alias', ?3, 2, 1)",
                rusqlite::params![t_m42_msg, t_m42_msg_ns, t_m42_msg_ns + 1000],
            )
            .unwrap();
            // rowid=2 (<= floor 2!), lexicographically HIGHER id `"z_ineligible"` at t_m42_rep
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, checkout_state)
                 VALUES ('z_ineligible', 'codex', 'claude', 'M42Proj', 'Pre-rearm reply', 'b', 'thr_r', 'note', 'unread', ?1, ?2, 'alias')",
                rusqlite::params![t_m42_rep, t_m42_rep_ns],
            )
            .unwrap();
            // rowid=3 (> floor 2!), lexicographically LOWER id `"a_eligible"` at EXACT SAME t_m42_rep!
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, checkout_state)
                 VALUES ('a_eligible', 'codex', 'claude', 'M42Proj', 'Post-rearm reply', 'b', 'thr_r', 'note', 'unread', ?1, ?2, 'alias')",
                rusqlite::params![t_m42_rep, t_m42_rep_ns],
            )
            .unwrap();
            // M42-02: Unicode & control whitespace synthetic subjects!
            assert!(is_synthetic_dispatch_subject("\t[falha]\n"));
            assert!(is_synthetic_dispatch_subject("\u{00A0}[spawn]"));
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, checkout_state)
                 VALUES ('syn_tab_nl', 'claude', 'codex', 'M42Proj', '\t[falha]\n', 'b', 'thr_s1', 'note', 'unread', ?1, ?2, 'alias')",
                rusqlite::params![t_m42_msg, t_m42_msg_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, checkout_state)
                 VALUES ('syn_nbsp', 'codex', 'claude', 'M42Proj', '\u{00A0}[spawn]', 'b', 'thr_s2', 'note', 'unread', ?1, ?2, 'alias')",
                rusqlite::params![t_m42_rep, t_m42_rep_ns],
            )
            .unwrap();
        }
        let unread_m42 = db_m42.list_unread_for_sweep_page(None, 50).unwrap();
        assert!(
            !unread_m42.iter().any(|m| m.id == "syn_tab_nl" || m.id == "syn_nbsp"),
            "M42-02: SQL unread sweep UDF MUST exclude `\\t[falha]\\n` and `\\u{{00A0}}[spawn]`!"
        );
        let (rep_m42, _) = db_m42
            .list_targeted_peer_replies_for_pair_page("codex", "claude", t_m42_msg_ns, None, 50)
            .unwrap();
        assert!(
            !rep_m42.iter().any(|m| m.id == "syn_nbsp"),
            "M42-02: SQL reply sweep UDF MUST exclude `\\u{{00A0}}[spawn]`!"
        );
        let healed_m42 = sweep_replied_peer_messages(&db_m42);
        assert_eq!(
            healed_m42, 1,
            "M42-01: Equal-timestamp ineligible reply (`z_ineligible`, rowid=2) MUST NOT shadow eligible reply (`a_eligible`, rowid=3)!"
        );
        let st_m42: String = rusqlite::Connection::open(&m42_path)
            .unwrap()
            .query_row(
                "SELECT status FROM agent_messages WHERE id = 'msg_m42_floor'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(st_m42, "read");

        // -----------------------------------------------------------------------
        // L42-01: `list_active_leases` MUST propagate prune SQL failures AND `get_status`
        // MUST report `expiring_soon_leases` in `status_errors`!
        // -----------------------------------------------------------------------
        let l4201_path = base.join("l4201_lease_prune.db");
        let db_l4201 = Db::open(&l4201_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&l4201_path).unwrap();
            let expired_ts = (Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
            raw.execute(
                "INSERT INTO agent_file_leases (id, repo_path, file_pattern, is_literal, holder_provider, holder_session, reason, expires_at, created_at)
                 VALUES ('ls_exp', '/tmp/repo', 'a.rs', 1, 'codex', 's1', 'test', ?1, ?1)",
                rusqlite::params![expired_ts],
            )
            .unwrap();
            raw.execute_batch(
                "CREATE TRIGGER block_lease_prune BEFORE DELETE ON agent_file_leases
                 BEGIN SELECT RAISE(ABORT, 'blocked_prune'); END;",
            )
            .unwrap();
        }
        assert!(
            db_l4201.list_active_leases(None).is_err(),
            "L42-01: list_active_leases MUST propagate prune_expired_leases SQL errors!"
        );
        let st_l4201 = get_status(&db_l4201, &cfg);
        assert!(
            st_l4201
                .status_errors
                .iter()
                .any(|e| e.contains("expiring_soon_leases")),
            "L42-01: get_status MUST surface expiring_soon_leases failure in status_errors! Got: {:?}",
            st_l4201.status_errors
        );

        // -----------------------------------------------------------------------
        // L42-02: Cycle 40 provenance completeness:
        // (a) Earlier claimed session `ses_earlier` proves later `ses_corrupt` (`legacy_unclaimed=1`)
        //     is post-Cycle-38 -> migration revokes `ses_corrupt.legacy_unclaimed = 0`!
        // (b) Standalone unverified `ses_unver` (`legacy_unclaimed=1`, no earlier claimed) rejects
        //     unauthenticated `ack_spawned_session` (`ExternalRelay` transition -> `ClaimConflict`)!
        // -----------------------------------------------------------------------
        let c40_a_path = base.join("l4202_c40_revoke.db");
        let c40_b_path = base.join("l4202_c40_ack.db");
        let repo_l2 = base.join("RepoL4202");
        std::fs::create_dir_all(&repo_l2).unwrap();
        let repo_l2_s = repo_l2.to_string_lossy().to_string();
        let (ck_l2, _) = crate::config::snapshot_checkout_identity_strict(&repo_l2_s).unwrap();
        let t_early = "2026-12-18T00:10:00Z";
        let t_early_ns = crate::db::parse_rfc3339_utc_nanos(t_early).unwrap();
        let t_late = "2026-12-18T00:20:00Z";
        let t_late_ns = crate::db::parse_rfc3339_utc_nanos(t_late).unwrap();
        let c40_ddl = "CREATE TABLE spawned_sessions (
            id TEXT PRIMARY KEY, target_provider TEXT NOT NULL, requested_by TEXT NOT NULL,
            model TEXT, repo_path TEXT NOT NULL, project TEXT NOT NULL DEFAULT 'global',
            title TEXT NOT NULL, prompt TEXT NOT NULL, mode TEXT NOT NULL DEFAULT 'cli_autonomous',
            status TEXT NOT NULL DEFAULT 'queued', external_session_id TEXT, output_summary TEXT,
            error TEXT, created_at TEXT NOT NULL, started_at TEXT, finished_at TEXT,
            delivered_msg_ids TEXT NOT NULL DEFAULT '[]', delivery_trusted INTEGER NOT NULL DEFAULT 0,
            state_updated_at TEXT, checkout_canon_key TEXT, checkout_requires_git INTEGER,
            claim_token TEXT, claim_expires_at TEXT, spawn_notification_msg_id TEXT,
            created_at_ns INTEGER, legacy_unclaimed INTEGER NOT NULL DEFAULT 0
        );";
        {
            let raw = rusqlite::Connection::open(&c40_a_path).unwrap();
            raw.execute_batch(c40_ddl).unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, external_session_id, created_at, started_at, delivered_msg_ids, delivery_trusted, checkout_canon_key, checkout_requires_git, claim_token, created_at_ns, legacy_unclaimed)
                 VALUES ('ses_earlier_clm', 'codex', 'claude', ?1, 'RepoL4202', 'Earlier', 'p', 'antigravity_queue', 'succeeded', 'c1', ?2, ?2, '[]', 0, ?3, 0, 'clm_earlier', ?4, 0)",
                rusqlite::params![repo_l2_s, t_early, ck_l2, t_early_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, external_session_id, created_at, started_at, delivered_msg_ids, delivery_trusted, checkout_canon_key, checkout_requires_git, claim_token, created_at_ns, legacy_unclaimed)
                 VALUES ('ses_later_corrupt', 'codex', 'claude', ?1, 'RepoL4202', 'Corrupt', 'p', 'antigravity_queue', 'dispatched_to_app', 'c2', ?2, ?2, '[]', 1, ?3, 0, NULL, ?4, 1)",
                rusqlite::params![repo_l2_s, t_late, ck_l2, t_late_ns],
            )
            .unwrap();
        }
        let db_c40_a = Db::open(&c40_a_path).unwrap();
        let (revoked_leg, revoked_ver): (i64, i64) = rusqlite::Connection::open(&c40_a_path)
            .unwrap()
            .query_row(
                "SELECT legacy_unclaimed, legacy_unclaimed_verified FROM spawned_sessions WHERE id = 'ses_later_corrupt'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (revoked_leg, revoked_ver),
            (0, 0),
            "L42-02: Earlier claimed session MUST cause migration to revoke later corrupted legacy_unclaimed row!"
        );

        {
            let raw = rusqlite::Connection::open(&c40_b_path).unwrap();
            raw.execute_batch(c40_ddl).unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, external_session_id, created_at, started_at, delivered_msg_ids, delivery_trusted, checkout_canon_key, checkout_requires_git, claim_token, created_at_ns, legacy_unclaimed)
                 VALUES ('ses_unver_ack', 'codex', 'claude', ?1, 'RepoL4202', 'UnverAck', 'p', 'antigravity_queue', 'dispatched_to_app', 'c3', ?2, ?2, '[]', 1, ?3, 0, NULL, ?4, 1)",
                rusqlite::params![repo_l2_s, t_late, ck_l2, t_late_ns],
            )
            .unwrap();
        }
        let db_c40_b = Db::open(&c40_b_path).unwrap();
        let ack_err = ack_spawned_session(
            &db_c40_b,
            &tx,
            "ses_unver_ack",
            AckSpawnedSessionReq {
                status: "succeeded".into(),
                external_session_id: Some("c3".into()),
                output_summary: Some("unauth ack".into()),
                error: None,
                claim_token: None,
            },
        );
        assert!(
            matches!(
                ack_err,
                Err(crate::db::SessionTransitionError::ClaimConflict { .. })
            ),
            "L42-02: Unverified legacy_unclaimed row MUST reject unauthenticated ack_spawned_session with ClaimConflict! Got: {ack_err:?}"
        );

        drop(db_h1);
        drop(db_c41_reopened);
        drop(db_m42);
        drop(db_l4201);
        drop(db_c40_a);
        drop(db_c40_b);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Cycle 44 hardening regression suite closing EVERY Cycle 43 Codex audit finding:
    /// - H43-01: Verified pre-Cycle-38 legacy active relay REJECTS tokenless REST/MCP generic ack
    /// - H43-02: Real Cycle 41 DB with `status = 'ack'` AND rolled-back pre-rearm historical reply
    ///   (`R.created_at_ns > tomb_ns`) restores `'unread'`, sets `rearm_after_rowid >= R.rowid`,
    ///   and blocks historical reply re-ack
    /// - H43-03 (A & B): Real Cycle 42 DB preserves valid post-rearm owner with equal/rolled-back
    ///   timestamp (populating BOTH `message_deliveries.delivery_generation` AND `spawned_sessions.delivered_msg_generations`),
    ///   while unconditionally stripping historical session A with future clock-skewed timestamp!
    /// - H43-04 + L43-02: `read_agent_inbox_atomic` marks plain notes and explicitly reports
    ///   protected conflicts in one `BEGIN IMMEDIATE` transaction
    /// - M43-04: Post-rearm reply with clock rolled back 5s before `rearmed_at_ns` (`>= msg_dt`,
    ///   `rowid > rearm_after_rowid`) IS discovered and acknowledged by `sweep_replied_peer_messages`
    /// - L43-01: Complete revocation clears `delivered_msg_generations = '{}'` AND migration prunes
    ///   orphan `delivered_msg_generations` on sessions whose `delivered_msg_ids` is `'[]'`
    #[tokio::test]
    async fn cycle44_h43_01_04_m43_03_05_l43_01_02_hardening_suite() {
        use rusqlite::OptionalExtension;
        let base = std::env::temp_dir().join(format!(
            "equinox_c44_hardening_{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let (tx, _rx) = broadcast::channel::<String>(16);

        // -----------------------------------------------------------------------
        // H43-01: Verified pre-Cycle-38 active relay MUST reject tokenless generic ack!
        // -----------------------------------------------------------------------
        let h1_path = base.join("h4301_legacy_no_token.db");
        let repo_h1 = base.join("RepoH4301");
        std::fs::create_dir_all(&repo_h1).unwrap();
        let repo_h1_s = repo_h1.to_string_lossy().to_string();
        let t_leg = (Utc::now() - chrono::Duration::minutes(15)).to_rfc3339();
        {
            // Genuine pre-Cycle-38 schema (NO `claim_token`, NO `legacy_unclaimed`)
            let raw = rusqlite::Connection::open(&h1_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE agent_messages (
                    id TEXT PRIMARY KEY, from_provider TEXT NOT NULL, to_provider TEXT NOT NULL,
                    project TEXT NOT NULL DEFAULT 'global', subject TEXT NOT NULL, body TEXT NOT NULL,
                    thread_id TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'note',
                    status TEXT NOT NULL DEFAULT 'unread', created_at TEXT NOT NULL
                );
                CREATE TABLE spawned_sessions (
                    id TEXT PRIMARY KEY, target_provider TEXT NOT NULL, requested_by TEXT NOT NULL,
                    model TEXT, repo_path TEXT NOT NULL, project TEXT NOT NULL DEFAULT 'global',
                    title TEXT NOT NULL, prompt TEXT NOT NULL, mode TEXT NOT NULL DEFAULT 'cli_autonomous',
                    status TEXT NOT NULL DEFAULT 'queued', external_session_id TEXT, output_summary TEXT,
                    error TEXT, created_at TEXT NOT NULL, started_at TEXT, finished_at TEXT,
                    delivered_msg_ids TEXT NOT NULL DEFAULT '[]', delivery_trusted INTEGER NOT NULL DEFAULT 0
                );",
            )
            .unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at)
                 VALUES ('msg_leg_h1', 'claude', 'codex', ?1, 'Legacy mission', 'b', 'thr_l', 'coordination', 'unread', ?2)",
                rusqlite::params![repo_h1_s, t_leg],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at)
                 VALUES ('msg_plain_h1', 'claude', 'codex', ?1, 'Plain note', 'b', 'thr_p', 'note', 'unread', ?2)",
                rusqlite::params![repo_h1_s, t_leg],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, external_session_id, created_at, started_at, delivered_msg_ids, delivery_trusted)
                 VALUES ('ses_leg_h1', 'codex', 'claude', ?1, 'RepoH4301', 'Leg', 'p', 'antigravity_queue', 'dispatched_to_app', 'conv_l', ?2, ?2, '[\"msg_leg_h1\"]', 1)",
                rusqlite::params![repo_h1_s, t_leg],
            )
            .unwrap();
        }
        let db_h1 = Db::open(&h1_path).unwrap();
        // Confirm migration really marked it verified pre-Cycle-38 legacy (`1, 1`)!
        let (leg, leg_v): (i64, i64) = rusqlite::Connection::open(&h1_path)
            .unwrap()
            .query_row(
                "SELECT legacy_unclaimed, legacy_unclaimed_verified FROM spawned_sessions WHERE id = 'ses_leg_h1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((leg, leg_v), (1, 1));
        assert!(
            matches!(
                db_h1
                    .mark_agent_message_status_authorized("msg_leg_h1", "read", None)
                    .unwrap(),
                crate::db::MarkMessageStatusOutcome::ProtectedDeliveryConflict(_)
            ),
            "H43-01: Verified pre-Cycle-38 legacy active relay MUST reject tokenless generic ack!"
        );
        // H43-04 + L43-02: Atomic inbox read+mark_read marks plain note and reports legacy mission as protected!
        let inbox_res = db_h1
            .read_agent_inbox_atomic(Some("codex"), true, 20, true, None)
            .unwrap();
        assert_eq!(inbox_res.marked_read_ids, vec!["msg_plain_h1".to_string()]);
        assert_eq!(inbox_res.protected_conflicts.len(), 1);
        assert_eq!(inbox_res.protected_conflicts[0].0, "msg_leg_h1");

        // -----------------------------------------------------------------------
        // H43-02 + H43-03 (B): Real Cycle 41 DB with `status = 'ack'`, rolled-back
        // pre-rearm historical reply (`R.ts > tomb_ts`), AND future-clock historical session A!
        // -----------------------------------------------------------------------
        let h2_path = base.join("h4302_c41_ack_rollback.db");
        let repo_h2 = base.join("RepoH4302");
        std::fs::create_dir_all(&repo_h2).unwrap();
        let repo_h2_s = repo_h2.to_string_lossy().to_string();
        let (ck_h2, _) = crate::config::snapshot_checkout_identity_strict(&repo_h2_s).unwrap();
        let t0_dt = Utc::now() - chrono::Duration::minutes(30);
        let t_msg = t0_dt.to_rfc3339();
        let t_msg_ns = crate::db::parse_rfc3339_utc_nanos(&t_msg).unwrap();
        let t_tomb = (t0_dt + chrono::Duration::minutes(2)).to_rfc3339();
        // Historical reply & historical session A have clock-skewed FUTURE timestamps > `t_tomb`!
        let t_skew = (t0_dt + chrono::Duration::minutes(10)).to_rfc3339();
        let t_skew_ns = crate::db::parse_rfc3339_utc_nanos(&t_skew).unwrap();
        {
            let raw = rusqlite::Connection::open(&h2_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE agent_messages (
                    id TEXT PRIMARY KEY, from_provider TEXT NOT NULL, to_provider TEXT NOT NULL,
                    project TEXT NOT NULL DEFAULT 'global', subject TEXT NOT NULL, body TEXT NOT NULL,
                    thread_id TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'note',
                    session_outcome TEXT, status TEXT NOT NULL DEFAULT 'unread', created_at TEXT NOT NULL,
                    checkout_canon_key TEXT, checkout_requires_git INTEGER,
                    checkout_state TEXT, created_at_ns INTEGER,
                    execution_verified INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE spawned_sessions (
                    id TEXT PRIMARY KEY, target_provider TEXT NOT NULL, requested_by TEXT NOT NULL,
                    model TEXT, repo_path TEXT NOT NULL, project TEXT NOT NULL DEFAULT 'global',
                    title TEXT NOT NULL, prompt TEXT NOT NULL, mode TEXT NOT NULL DEFAULT 'cli_autonomous',
                    status TEXT NOT NULL DEFAULT 'queued', external_session_id TEXT, output_summary TEXT,
                    error TEXT, created_at TEXT NOT NULL, started_at TEXT, finished_at TEXT,
                    delivered_msg_ids TEXT NOT NULL DEFAULT '[]', delivery_trusted INTEGER NOT NULL DEFAULT 0,
                    state_updated_at TEXT, checkout_canon_key TEXT, checkout_requires_git INTEGER,
                    claim_token TEXT, claim_expires_at TEXT, spawn_notification_msg_id TEXT,
                    created_at_ns INTEGER, legacy_unclaimed INTEGER NOT NULL DEFAULT 0,
                    execution_started INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE message_deliveries (
                    msg_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'active',
                    updated_at TEXT NOT NULL
                );
                CREATE TABLE message_delivery_rearms (
                    msg_id TEXT NOT NULL, session_id TEXT NOT NULL, rearmed_at TEXT NOT NULL,
                    PRIMARY KEY (msg_id, session_id)
                );",
            )
            .unwrap();
            // Mission M with REST default `'ack'` status!
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_canon_key, checkout_requires_git, checkout_state, created_at_ns, execution_verified)
                 VALUES ('msg_c41_ack', 'claude', 'codex', ?1, 'C41 acked', 'b', 'thr_a', 'coordination', 'ack', ?2, ?3, 0, 'resolved', ?4, 0)",
                rusqlite::params![repo_h2_s, t_msg, ck_h2, t_msg_ns],
            )
            .unwrap();
            // Historical pre-rearm reply with clock-skewed timestamp > `t_tomb`!
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_canon_key, checkout_requires_git, checkout_state, created_at_ns, execution_verified)
                 VALUES ('rep_skew_old', 'codex', 'claude', ?1, 'Old skew reply', 'b', 'thr_other', 'note', 'unread', ?2, ?3, 0, 'resolved', ?4, 0)",
                rusqlite::params![repo_h2_s, t_skew, ck_h2, t_skew_ns],
            )
            .unwrap();
            // Historical session A (`execution_started = 1`) NOT in `message_deliveries` with clock-skewed future timestamp > `t_tomb`!
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, external_session_id, created_at, started_at, finished_at, delivered_msg_ids, delivery_trusted, checkout_canon_key, checkout_requires_git, claim_token, created_at_ns, execution_started)
                 VALUES ('ses_skew_hist_a', 'codex', 'claude', ?1, 'RepoH4302', 'Skew A', 'p', 'antigravity_queue', 'failed', 'conv_sa', ?2, ?2, ?2, '[\"msg_c41_ack\"]', 1, ?3, 0, 'clm_sa', ?4, 1)",
                rusqlite::params![repo_h2_s, t_skew, ck_h2, t_skew_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_delivery_rearms (msg_id, session_id, rearmed_at)
                 VALUES ('msg_c41_ack', 'ses_rearmed_b', ?1)",
                rusqlite::params![t_tomb],
            )
            .unwrap();
        }
        let db_h2 = Db::open(&h2_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&h2_path).unwrap();
            let (st, floor_rowid): (String, Option<i64>) = raw
                .query_row(
                    "SELECT status, rearm_after_rowid FROM agent_messages WHERE id = 'msg_c41_ack'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(st, "unread", "H43-02 A: Cycle 41 `status='ack'` mission MUST be restored to unread!");
            let rep_rowid: i64 = raw
                .query_row("SELECT rowid FROM agent_messages WHERE id = 'rep_skew_old'", [], |r| r.get(0))
                .unwrap();
            assert!(
                floor_rowid.unwrap_or(0) >= rep_rowid,
                "H43-02 B: Migration floor MUST cover rolled-back historical reply rowid ({floor_rowid:?} >= {rep_rowid})!"
            );
            let (a_ids, a_trusted): (String, i64) = raw
                .query_row(
                    "SELECT delivered_msg_ids, delivery_trusted FROM spawned_sessions WHERE id = 'ses_skew_hist_a'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(a_ids, "[]", "H43-03 B: Clock-skewed historical session A MUST be stripped!");
            assert_eq!(a_trusted, 0);
            let md_resurrected: Option<String> = raw
                .query_row(
                    "SELECT session_id FROM message_deliveries WHERE msg_id = 'msg_c41_ack'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .unwrap();
            assert_eq!(
                md_resurrected, None,
                "H43-03 B: Clock-skewed historical session A MUST NEVER be resurrected into message_deliveries!"
            );
        }
        assert_eq!(
            sweep_replied_peer_messages(&db_h2),
            0,
            "H43-02 B: Clock-skewed pre-rearm reply MUST NOT re-ack migrated mission!"
        );

        // -----------------------------------------------------------------------
        // H43-03 (A) + L43-01: Real Cycle 42 DB upgrade where valid post-rearm owner
        // `ses_c42_new` has ROLLED-BACK timestamp < `rearmed_at_ns` AND owns `message_deliveries`
        // + orphan `delivered_msg_generations` on an empty-ID session!
        // -----------------------------------------------------------------------
        let h3_path = base.join("h4303_c42_owner_preserve.db");
        let repo_h3 = base.join("RepoH4303");
        std::fs::create_dir_all(&repo_h3).unwrap();
        let repo_h3_s = repo_h3.to_string_lossy().to_string();
        let (ck_h3, _) = crate::config::snapshot_checkout_identity_strict(&repo_h3_s).unwrap();
        let t_rearm_c42 = (t0_dt + chrono::Duration::minutes(5)).to_rfc3339();
        let t_rearm_c42_ns = crate::db::parse_rfc3339_utc_nanos(&t_rearm_c42).unwrap();
        let t_new_rolled_back = (t0_dt + chrono::Duration::minutes(4)).to_rfc3339();
        let t_new_rb_ns = crate::db::parse_rfc3339_utc_nanos(&t_new_rolled_back).unwrap();
        {
            // Real Cycle 42 schema (has `rearmed_at_ns`, `rearm_after_rowid`, `legacy_unclaimed_verified`,
            // `execution_started`; LACKS `delivery_generation` and `delivered_msg_generations`!)
            let raw = rusqlite::Connection::open(&h3_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE agent_messages (
                    id TEXT PRIMARY KEY, from_provider TEXT NOT NULL, to_provider TEXT NOT NULL,
                    project TEXT NOT NULL DEFAULT 'global', subject TEXT NOT NULL, body TEXT NOT NULL,
                    thread_id TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'note',
                    session_outcome TEXT, status TEXT NOT NULL DEFAULT 'unread', created_at TEXT NOT NULL,
                    checkout_canon_key TEXT, checkout_requires_git INTEGER,
                    checkout_state TEXT, created_at_ns INTEGER,
                    execution_verified INTEGER NOT NULL DEFAULT 0,
                    rearmed_at_ns INTEGER, rearm_after_rowid INTEGER
                );
                CREATE TABLE spawned_sessions (
                    id TEXT PRIMARY KEY, target_provider TEXT NOT NULL, requested_by TEXT NOT NULL,
                    model TEXT, repo_path TEXT NOT NULL, project TEXT NOT NULL DEFAULT 'global',
                    title TEXT NOT NULL, prompt TEXT NOT NULL, mode TEXT NOT NULL DEFAULT 'cli_autonomous',
                    status TEXT NOT NULL DEFAULT 'queued', external_session_id TEXT, output_summary TEXT,
                    error TEXT, created_at TEXT NOT NULL, started_at TEXT, finished_at TEXT,
                    delivered_msg_ids TEXT NOT NULL DEFAULT '[]', delivery_trusted INTEGER NOT NULL DEFAULT 0,
                    state_updated_at TEXT, checkout_canon_key TEXT, checkout_requires_git INTEGER,
                    claim_token TEXT, claim_expires_at TEXT, spawn_notification_msg_id TEXT,
                    created_at_ns INTEGER, legacy_unclaimed INTEGER NOT NULL DEFAULT 0,
                    legacy_unclaimed_verified INTEGER NOT NULL DEFAULT 0,
                    execution_started INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE message_deliveries (
                    msg_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'active',
                    updated_at TEXT NOT NULL
                );
                CREATE TABLE message_delivery_rearms (
                    msg_id TEXT NOT NULL, session_id TEXT NOT NULL, rearmed_at TEXT NOT NULL,
                    rearmed_at_ns INTEGER,
                    PRIMARY KEY (msg_id, session_id)
                );",
            )
            .unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_canon_key, checkout_requires_git, checkout_state, created_at_ns, rearmed_at_ns, rearm_after_rowid)
                 VALUES ('msg_c42_live', 'claude', 'codex', ?1, 'C42 live', 'b', 'thr_42', 'coordination', 'unread', ?2, ?3, 0, 'resolved', ?4, ?5, 1)",
                rusqlite::params![repo_h3_s, t_msg, ck_h3, t_msg_ns, t_rearm_c42_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_delivery_rearms (msg_id, session_id, rearmed_at, rearmed_at_ns)
                 VALUES ('msg_c42_live', 'ses_c42_old', ?1, ?2)",
                rusqlite::params![t_rearm_c42, t_rearm_c42_ns],
            )
            .unwrap();
            // Genuine post-rearm Cycle 42 session with ROLLED-BACK timestamp < `t_rearm_c42_ns`!
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, external_session_id, created_at, started_at, delivered_msg_ids, delivery_trusted, checkout_canon_key, checkout_requires_git, claim_token, created_at_ns, execution_started)
                 VALUES ('ses_c42_new', 'codex', 'claude', ?1, 'RepoH4303', 'New C42', 'p', 'antigravity_queue', 'dispatched_to_app', 'conv_42', ?2, ?2, '[\"msg_c42_live\"]', 1, ?3, 0, 'clm_42', ?4, 1)",
                rusqlite::params![repo_h3_s, t_new_rolled_back, ck_h3, t_new_rb_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_deliveries (msg_id, session_id, status, updated_at)
                 VALUES ('msg_c42_live', 'ses_c42_new', 'active', ?1)",
                rusqlite::params![t_new_rolled_back],
            )
            .unwrap();
        }
        let db_h3 = Db::open(&h3_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&h3_path).unwrap();
            let md_row: Option<(String, i64)> = raw
                .query_row(
                    "SELECT session_id, delivery_generation FROM message_deliveries WHERE msg_id = 'msg_c42_live'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .unwrap();
            assert_eq!(
                md_row,
                Some(("ses_c42_new".to_string(), 1)),
                "H43-03 A: Genuine Cycle 42 post-rearm reservation with rolled-back timestamp MUST survive first upgrade!"
            );
            let (s_ids, s_gens): (String, String) = raw
                .query_row(
                    "SELECT delivered_msg_ids, delivered_msg_generations FROM spawned_sessions WHERE id = 'ses_c42_new'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(s_ids, "[\"msg_c42_live\"]");
            assert!(
                s_gens.contains("\"msg_c42_live\":1"),
                "H43-03 A: Migration MUST populate delivered_msg_generations on preserved owner! Got: {s_gens}"
            );
            // L43-01: Seed orphan `delivered_msg_generations` on an empty-ID session -> reopen MUST prune to `{}`!
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, created_at, delivered_msg_ids, delivered_msg_generations, delivery_trusted)
                 VALUES ('ses_orphan_gen', 'codex', 'claude', ?1, 'RepoH4303', 'Orphan', 'p', 'antigravity_queue', 'failed', ?2, '[]', '{\"stale_msg\":9}', 0)",
                rusqlite::params![repo_h3_s, t_msg],
            )
            .unwrap();
        }
        drop(db_h3);
        let db_h3_re = Db::open(&h3_path).unwrap();
        let orphan_gens: String = rusqlite::Connection::open(&h3_path)
            .unwrap()
            .query_row(
                "SELECT delivered_msg_generations FROM spawned_sessions WHERE id = 'ses_orphan_gen'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            orphan_gens, "{}",
            "L43-01: Migration MUST prune orphan delivered_msg_generations even when delivered_msg_ids is empty!"
        );
        // Also verify complete revocation (`fail_prelaunch_session_atomic`) clears `delivered_msg_generations = '{}'`!
        {
            let raw = rusqlite::Connection::open(&h3_path).unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, created_at, delivered_msg_ids, delivered_msg_generations, delivery_trusted)
                 VALUES ('ses_prelaunch_rev', 'codex', 'claude', ?1, 'RepoH4303', 'Rev', 'p', 'cli_autonomous', 'queued', ?2, '[\"m_rev\"]', '{\"m_rev\":2}', 0)",
                rusqlite::params![repo_h3_s, t_msg],
            )
            .unwrap();
        }
        let _ = db_h3_re
            .fail_prelaunch_session_atomic(
                "ses_prelaunch_rev",
                None,
                Some("prelaunch".into()),
                &Utc::now().to_rfc3339(),
            )
            .unwrap();
        let rev_gens: String = rusqlite::Connection::open(&h3_path)
            .unwrap()
            .query_row(
                "SELECT delivered_msg_generations FROM spawned_sessions WHERE id = 'ses_prelaunch_rev'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rev_gens, "{}", "L43-01: Complete revocation MUST clear delivered_msg_generations!");

        // -----------------------------------------------------------------------
        // M43-04: Post-rearm reply inserted AFTER `rearm_after_rowid` with wall clock
        // rolled back 5s BEFORE `rearmed_at_ns` (still >= `msg.created_at_ns`) MUST be swept!
        // -----------------------------------------------------------------------
        let m4_path = base.join("m4304_rollback_reply.db");
        let db_m4 = Db::open(&m4_path).unwrap();
        let t_src = "2026-12-18T04:00:00Z";
        let t_src_ns = crate::db::parse_rfc3339_utc_nanos(t_src).unwrap();
        let t_rearm_m4_ns = crate::db::parse_rfc3339_utc_nanos("2026-12-18T04:05:00Z").unwrap();
        // Reply clock rolled back 5s before `rearmed_at_ns` (04:04:55Z), STILL >= `t_src` (04:00:00Z)
        // AND rowid=2 > rearm_after_rowid=1!
        let t_rep_rb = "2026-12-18T04:04:55Z";
        let t_rep_rb_ns = crate::db::parse_rfc3339_utc_nanos(t_rep_rb).unwrap();
        {
            let raw = rusqlite::Connection::open(&m4_path).unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, checkout_state, rearmed_at_ns, rearm_after_rowid, delivery_generation)
                 VALUES ('msg_m4304', 'claude', 'codex', 'M4304Proj', 'Rollback sweep', 'b', 'thr_m4', 'note', 'unread', ?1, ?2, 'alias', ?3, 1, 1)",
                rusqlite::params![t_src, t_src_ns, t_rearm_m4_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, checkout_state)
                 VALUES ('rep_m4304_rb', 'codex', 'claude', 'M4304Proj', 'Post-rearm rolled back', 'b', 'thr_r4', 'note', 'unread', ?1, ?2, 'alias')",
                rusqlite::params![t_rep_rb, t_rep_rb_ns],
            )
            .unwrap();
        }
        assert_eq!(
            sweep_replied_peer_messages(&db_m4),
            1,
            "M43-04: Legitimate post-rearm reply (rowid > floor, ts >= msg_ts, ts < rearmed_at_ns - 5s) MUST be acknowledged by sweep!"
        );

        let _ = tx;
        drop(db_h1);
        drop(db_h2);
        drop(db_h3_re);
        drop(db_m4);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Cycle 45 hardening regression suite closing EVERY Cycle 44 Codex audit finding:
    /// - H44-01: Legacy Cycle 42 upgrade preserves protected failure ledger states (`uncertain_timeout`
    ///   AND `failed_after_handoff`), stamping BOTH `message_deliveries.delivery_generation` AND
    ///   `spawned_sessions.delivered_msg_generations`, preventing duplicate Watchdog dispatch!
    /// - H44-02: Staged Cycle 41 -> Cycle 43 -> Cycle 45 upgrade repairs `status='ack'`, raises
    ///   defective Cycle 43 `rearm_after_rowid` floors above skewed historical replies, preserves
    ///   ambiguous already-`read` evidence in `schema_meta`, stamps `rearmed_generation`, and is idempotent!
    /// - H44-03: Rearmed mission (`delivery_generation > 0`) exposes `delivery_generation` in snapshots,
    ///   rejects delayed REST ack without `expected_generation` or with stale generation, and accepts
    ///   exact matching `expected_generation`!
    /// - M44-03: Session JSON alone (`delivered_msg_generations = {"msg":1}` or future `{"msg":2}`)
    ///   absent from `message_deliveries` NEVER resurrects a ledger reservation!
    /// - L44-01: Post-migration Cycle 41 predecessor fixture exercises BOTH `execution_started = 0` and `1`!
    #[tokio::test]
    async fn cycle45_h44_01_03_m44_03_l44_01_hardening_suite() {
        use rusqlite::OptionalExtension;
        let base = std::env::temp_dir().join(format!(
            "equinox_c45_hardening_{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let (tx, _rx) = broadcast::channel::<String>(16);
        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        cfg.providers.claude_bin = "__nonexistent_claude_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let _ = set_auto_wake_enabled(true);

        // -----------------------------------------------------------------------
        // H44-01 + L44-01: Cycle 42 upgrade MUST preserve `uncertain_timeout` AND
        // `failed_after_handoff` reservations (both `execution_started = 0` with `started_at`
        // and `execution_started = 1`), and Watchdog MUST NOT duplicate-dispatch them!
        // -----------------------------------------------------------------------
        let h1_path = base.join("h4401_protected_failures.db");
        let repo_h1 = base.join("RepoH4401");
        std::fs::create_dir_all(&repo_h1).unwrap();
        init_mock_git_repo(&repo_h1);
        let repo_h1_s = repo_h1.to_string_lossy().to_string();
        let (ck_h1, _) = crate::config::snapshot_checkout_identity_strict(&repo_h1_s).unwrap();
        let t_base_dt = Utc::now() - chrono::Duration::minutes(20);
        let t_m = t_base_dt.to_rfc3339();
        let t_m_ns = crate::db::parse_rfc3339_utc_nanos(&t_m).unwrap();
        let t_rearm = (t_base_dt + chrono::Duration::minutes(2)).to_rfc3339();
        let t_rearm_ns = crate::db::parse_rfc3339_utc_nanos(&t_rearm).unwrap();
        let t_sess = (t_base_dt + chrono::Duration::minutes(4)).to_rfc3339();
        let t_sess_ns = crate::db::parse_rfc3339_utc_nanos(&t_sess).unwrap();
        {
            let raw = rusqlite::Connection::open(&h1_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE agent_messages (
                    id TEXT PRIMARY KEY, from_provider TEXT NOT NULL, to_provider TEXT NOT NULL,
                    project TEXT NOT NULL DEFAULT 'global', subject TEXT NOT NULL, body TEXT NOT NULL,
                    thread_id TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'note',
                    session_outcome TEXT, status TEXT NOT NULL DEFAULT 'unread', created_at TEXT NOT NULL,
                    checkout_canon_key TEXT, checkout_requires_git INTEGER,
                    checkout_state TEXT, created_at_ns INTEGER,
                    execution_verified INTEGER NOT NULL DEFAULT 0,
                    rearmed_at_ns INTEGER, rearm_after_rowid INTEGER
                );
                CREATE TABLE spawned_sessions (
                    id TEXT PRIMARY KEY, target_provider TEXT NOT NULL, requested_by TEXT NOT NULL,
                    model TEXT, repo_path TEXT NOT NULL, project TEXT NOT NULL DEFAULT 'global',
                    title TEXT NOT NULL, prompt TEXT NOT NULL, mode TEXT NOT NULL DEFAULT 'cli_autonomous',
                    status TEXT NOT NULL DEFAULT 'queued', external_session_id TEXT, output_summary TEXT,
                    error TEXT, created_at TEXT NOT NULL, started_at TEXT, finished_at TEXT,
                    delivered_msg_ids TEXT NOT NULL DEFAULT '[]', delivery_trusted INTEGER NOT NULL DEFAULT 0,
                    state_updated_at TEXT, checkout_canon_key TEXT, checkout_requires_git INTEGER,
                    claim_token TEXT, claim_expires_at TEXT, spawn_notification_msg_id TEXT,
                    created_at_ns INTEGER, legacy_unclaimed INTEGER NOT NULL DEFAULT 0,
                    legacy_unclaimed_verified INTEGER NOT NULL DEFAULT 0,
                    execution_started INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE message_deliveries (
                    msg_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'active',
                    updated_at TEXT NOT NULL
                );
                CREATE TABLE message_delivery_rearms (
                    msg_id TEXT NOT NULL, session_id TEXT NOT NULL, rearmed_at TEXT NOT NULL,
                    rearmed_at_ns INTEGER,
                    PRIMARY KEY (msg_id, session_id)
                );",
            )
            .unwrap();
            // Mission 1: rearmed in Cycle 42, then timed out (`uncertain_timeout`, `execution_started = 0`, `started_at` set)
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_canon_key, checkout_requires_git, checkout_state, created_at_ns, rearmed_at_ns, rearm_after_rowid)
                 VALUES ('msg_c42_ut', 'claude', 'codex', ?1, 'Uncertain timeout', 'b', 'thr_ut', 'coordination', 'unread', ?2, ?3, 1, 'resolved', ?4, ?5, 1)",
                rusqlite::params![repo_h1_s, t_m, ck_h1, t_m_ns, t_rearm_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_delivery_rearms (msg_id, session_id, rearmed_at, rearmed_at_ns)
                 VALUES ('msg_c42_ut', 'ses_ut_prev', ?1, ?2)",
                rusqlite::params![t_rearm, t_rearm_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, error, created_at, started_at, finished_at, delivered_msg_ids, delivery_trusted, checkout_canon_key, checkout_requires_git, claim_token, created_at_ns, execution_started)
                 VALUES ('ses_ut_cur', 'codex', 'claude', ?1, 'RepoH4401', 'UT', 'p', 'antigravity_queue', 'failed', 'Timeout waiting', ?2, ?2, ?2, '[\"msg_c42_ut\"]', 0, ?3, 1, 'clm_ut', ?4, 0)",
                rusqlite::params![repo_h1_s, t_sess, ck_h1, t_sess_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_deliveries (msg_id, session_id, status, updated_at)
                 VALUES ('msg_c42_ut', 'ses_ut_cur', 'uncertain_timeout', ?1)",
                rusqlite::params![t_sess],
            )
            .unwrap();

            // Mission 2: rearmed in Cycle 42, then failed after handoff (`failed_after_handoff`, `execution_started = 1`)
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_canon_key, checkout_requires_git, checkout_state, created_at_ns, rearmed_at_ns, rearm_after_rowid)
                 VALUES ('msg_c42_fh', 'claude', 'codex', ?1, 'Failed handoff', 'b', 'thr_fh', 'coordination', 'unread', ?2, ?3, 1, 'resolved', ?4, ?5, 2)",
                rusqlite::params![repo_h1_s, t_m, ck_h1, t_m_ns, t_rearm_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_delivery_rearms (msg_id, session_id, rearmed_at, rearmed_at_ns)
                 VALUES ('msg_c42_fh', 'ses_fh_prev', ?1, ?2)",
                rusqlite::params![t_rearm, t_rearm_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, external_session_id, error, created_at, started_at, finished_at, delivered_msg_ids, delivery_trusted, checkout_canon_key, checkout_requires_git, claim_token, created_at_ns, execution_started)
                 VALUES ('ses_fh_cur', 'codex', 'claude', ?1, 'RepoH4401', 'FH', 'p', 'antigravity_queue', 'failed', 'conv_fh', 'crash', ?2, ?2, ?2, '[\"msg_c42_fh\"]', 1, ?3, 1, 'clm_fh', ?4, 1)",
                rusqlite::params![repo_h1_s, t_sess, ck_h1, t_sess_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_deliveries (msg_id, session_id, status, updated_at)
                 VALUES ('msg_c42_fh', 'ses_fh_cur', 'failed_after_handoff', ?1)",
                rusqlite::params![t_sess],
            )
            .unwrap();
        }
        let db_h1 = Db::open(&h1_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&h1_path).unwrap();
            let ut_row: Option<(String, String, i64)> = raw
                .query_row(
                    "SELECT session_id, status, delivery_generation FROM message_deliveries WHERE msg_id = 'msg_c42_ut'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .unwrap();
            assert_eq!(
                ut_row,
                Some(("ses_ut_cur".into(), "uncertain_timeout".into(), 1)),
                "H44-01: Cycle 42 `uncertain_timeout` reservation MUST be preserved with generation 1!"
            );
            let fh_row: Option<(String, String, i64)> = raw
                .query_row(
                    "SELECT session_id, status, delivery_generation FROM message_deliveries WHERE msg_id = 'msg_c42_fh'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .unwrap();
            assert_eq!(
                fh_row,
                Some(("ses_fh_cur".into(), "failed_after_handoff".into(), 1)),
                "H44-01: Cycle 42 `failed_after_handoff` reservation MUST be preserved with generation 1!"
            );
            let ut_gens: String = raw
                .query_row(
                    "SELECT delivered_msg_generations FROM spawned_sessions WHERE id = 'ses_ut_cur'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let fh_gens: String = raw
                .query_row(
                    "SELECT delivered_msg_generations FROM spawned_sessions WHERE id = 'ses_fh_cur'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(ut_gens.contains("\"msg_c42_ut\":1"), "H44-01: ses_ut_cur gens = {ut_gens}");
            assert!(fh_gens.contains("\"msg_c42_fh\":1"), "H44-01: ses_fh_cur gens = {fh_gens}");
        }
        // Watchdog MUST NOT duplicate-dispatch either protected mission!
        db_h1.record_known_checkout(&repo_h1_s, Some("RepoH4401")).unwrap();
        run_watchdog_patrol_once(&db_h1, &cfg, &engine, &tx).await;
        assert_eq!(
            db_h1.list_spawned_sessions(10).unwrap().len(),
            2,
            "H44-01: Watchdog MUST NOT duplicate-dispatch preserved uncertain_timeout / failed_after_handoff missions!"
        );

        // -----------------------------------------------------------------------
        // H44-02 + H46-01 + L46-01: Staged Cycle 41 -> Cycle 43 -> Cycle 47 upgrade!
        // Uses Cycle 43 (`0eb0800`)'s EXACT predecessor SQL to compute the staged floors:
        //   SELECT COALESCE(MAX(rowid), 0) FROM agent_messages
        //   WHERE (created_at_ns IS NOT NULL AND created_at_ns <= ?1) OR id = ?2
        // - `msg_s_ack`: left in `'ack'` by Cycle 43 -> Cycle 47 NEVER silently reopens `'ack'`
        //   (`H46-01`); preserves `'ack'`, stamps `rearm_provenance='staged_unverified'`, and records
        //   state-bound `{id, status:"ack", generation:1}` for explicit `/rearm(expected_generation=1)`.
        // - `msg_s_unread`: flipped to `'unread'` by Cycle 43 with defective floor 2 (below skewed
        //   reply rowid=4!) -> Cycle 47 repairs floor >= 4 (`c47_staged_floor_repaired`)!
        // - `msg_s_ambig`: already `'read'` -> preserved with state-bound evidence!
        // -----------------------------------------------------------------------
        let h2_path = base.join("h4402_staged_41_43_45.db");
        let repo_h2 = base.join("RepoH4402");
        std::fs::create_dir_all(&repo_h2).unwrap();
        let repo_h2_s = repo_h2.to_string_lossy().to_string();
        let (ck_h2, _) = crate::config::snapshot_checkout_identity_strict(&repo_h2_s).unwrap();
        let t_skew = (t_base_dt + chrono::Duration::minutes(10)).to_rfc3339();
        let t_skew_ns = crate::db::parse_rfc3339_utc_nanos(&t_skew).unwrap();
        {
            let raw = rusqlite::Connection::open(&h2_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE agent_messages (
                    id TEXT PRIMARY KEY, from_provider TEXT NOT NULL, to_provider TEXT NOT NULL,
                    project TEXT NOT NULL DEFAULT 'global', subject TEXT NOT NULL, body TEXT NOT NULL,
                    thread_id TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'note',
                    session_outcome TEXT, status TEXT NOT NULL DEFAULT 'unread', created_at TEXT NOT NULL,
                    checkout_canon_key TEXT, checkout_requires_git INTEGER,
                    checkout_state TEXT, created_at_ns INTEGER,
                    execution_verified INTEGER NOT NULL DEFAULT 0,
                    rearmed_at_ns INTEGER, rearm_after_rowid INTEGER,
                    delivery_generation INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE message_delivery_rearms (
                    msg_id TEXT NOT NULL, session_id TEXT NOT NULL, rearmed_at TEXT NOT NULL,
                    rearmed_at_ns INTEGER, rearmed_generation INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (msg_id, session_id)
                );",
            )
            .unwrap();
            // Insert all 4 messages first, then compute Cycle 43's EXACT predecessor floor SQL (`L46-01`)!
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_canon_key, checkout_requires_git, checkout_state, created_at_ns, rearmed_at_ns, delivery_generation)
                 VALUES ('msg_s_ack', 'claude', 'codex', ?1, 'Staged ack', 'b', 't1', 'coordination', 'ack', ?2, ?3, 0, 'resolved', ?4, ?5, 1)",
                rusqlite::params![repo_h2_s, t_m, ck_h2, t_m_ns, t_rearm_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_canon_key, checkout_requires_git, checkout_state, created_at_ns, rearmed_at_ns, delivery_generation)
                 VALUES ('msg_s_unread', 'claude', 'codex', ?1, 'Staged unread', 'b', 't2', 'coordination', 'unread', ?2, ?3, 0, 'resolved', ?4, ?5, 1)",
                rusqlite::params![repo_h2_s, t_m, ck_h2, t_m_ns, t_rearm_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_canon_key, checkout_requires_git, checkout_state, created_at_ns, rearmed_at_ns, delivery_generation)
                 VALUES ('msg_s_ambig', 'claude', 'codex', ?1, 'Staged ambig', 'b', 't3', 'coordination', 'read', ?2, ?3, 0, 'resolved', ?4, ?5, 1)",
                rusqlite::params![repo_h2_s, t_m, ck_h2, t_m_ns, t_rearm_ns],
            )
            .unwrap();
            // rowid=4: Skewed historical reply (`created_at_ns > rearmed_at_ns`, so Cycle 43 SQL excludes it!)
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_canon_key, checkout_requires_git, checkout_state, created_at_ns)
                 VALUES ('rep_s_skew', 'codex', 'claude', ?1, 'Skew reply', 'b', 't_r', 'note', 'unread', ?2, ?3, 0, 'resolved', ?4)",
                rusqlite::params![repo_h2_s, t_skew, ck_h2, t_skew_ns],
            )
            .unwrap();
            for mid in ["msg_s_ack", "msg_s_unread", "msg_s_ambig"] {
                // Authentic Cycle 43 predecessor SQL (`L46-01`): yields floor = 3 (strictly < skewed reply rowid 4)!
                let c43_floor: i64 = raw
                    .query_row(
                        "SELECT COALESCE(MAX(rowid), 0) FROM agent_messages
                         WHERE (created_at_ns IS NOT NULL AND created_at_ns <= ?1) OR id = ?2",
                        rusqlite::params![t_rearm_ns, mid],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(c43_floor, 3, "L46-01: Cycle 43 predecessor SQL must exclude skewed rowid=4!");
                raw.execute(
                    "UPDATE agent_messages SET rearm_after_rowid = ?2 WHERE id = ?1",
                    rusqlite::params![mid, c43_floor],
                )
                .unwrap();
                raw.execute(
                    "INSERT INTO message_delivery_rearms (msg_id, session_id, rearmed_at, rearmed_at_ns, rearmed_generation)
                     VALUES (?1, 'ses_c41_old', ?2, ?3, 0)",
                    rusqlite::params![mid, t_rearm, t_rearm_ns],
                )
                .unwrap();
            }
        }
        let read_recovery_snapshot = |path: &std::path::Path| {
            let raw = rusqlite::Connection::open(path).unwrap();
            let mut msgs: Vec<(String, String, i64, i64, Option<String>)> = Vec::new();
            for mid in ["msg_s_ack", "msg_s_unread", "msg_s_ambig"] {
                let row: (String, i64, i64, Option<String>) = raw
                    .query_row(
                        "SELECT status, rearm_after_rowid, delivery_generation, rearm_provenance
                         FROM agent_messages WHERE id = ?1",
                        rusqlite::params![mid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .unwrap();
                msgs.push((mid.to_string(), row.0, row.1, row.2, row.3));
            }
            let tombs: Vec<(String, i64)> = ["msg_s_ack", "msg_s_unread", "msg_s_ambig"]
                .iter()
                .map(|mid| {
                    let tg: i64 = raw
                        .query_row(
                            "SELECT rearmed_generation FROM message_delivery_rearms WHERE msg_id = ?1",
                            rusqlite::params![mid],
                            |r| r.get(0),
                        )
                        .unwrap();
                    ((*mid).to_string(), tg)
                })
                .collect();
            let ver: String = raw
                .query_row(
                    "SELECT value FROM schema_meta WHERE key = 'rearm_reconciliation_version'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let amb_meta: String = raw
                .query_row(
                    "SELECT value FROM schema_meta WHERE key = 'c47_ambiguous_legacy_rearms'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            (msgs, tombs, ver, amb_meta)
        };
        let db_h2 = Db::open(&h2_path).unwrap();
        let snap1 = read_recovery_snapshot(&h2_path);
        assert_eq!(
            snap1.0[0],
            ("msg_s_ack".into(), "ack".into(), 3, 1, Some("staged_unverified".into())),
            "H46-01: Staged non-unread `ack` MUST NOT be silently reopened!"
        );
        assert_eq!(
            snap1.0[1],
            ("msg_s_unread".into(), "unread".into(), 4, 1, Some("c47_staged_floor_repaired".into())),
            "H44-02 + H46-02: Staged unread floor MUST be repaired >= 4!"
        );
        assert_eq!(
            snap1.0[2],
            ("msg_s_ambig".into(), "read".into(), 3, 1, Some("staged_unverified".into())),
            "H44-02 + H46-01: Ambiguous already-read row MUST NOT be blindly flipped!"
        );
        assert_eq!(snap1.2, "c48_authoritative");
        assert!(snap1.3.contains("\"msg_s_ack\"") && snap1.3.contains("\"msg_s_ambig\""), "Got: {}", snap1.3);
        for (mid, tg) in &snap1.1 {
            assert_eq!(*tg, 1, "L46-01: Tombstone generation for {mid} MUST normalize to 1!");
        }
        // L46-01: Compare the COMPLETE recovery tuple across two consecutive reopens!
        drop(db_h2);
        let db_h2 = Db::open(&h2_path).unwrap();
        let snap2 = read_recovery_snapshot(&h2_path);
        assert_eq!(snap1, snap2, "L46-01: Reopen #1 MUST preserve the complete recovery tuple!");
        drop(db_h2);
        let db_h2 = Db::open(&h2_path).unwrap();
        let snap3 = read_recovery_snapshot(&h2_path);
        assert_eq!(snap1, snap3, "L46-01: Reopen #2 MUST preserve the complete recovery tuple!");
        // M46-01: Explicit operator `/rearm` on ownerless ambiguous legacy rows REQUIRES matching `expected_generation`!
        assert!(
            db_h2.rearm_message_delivery("msg_s_ambig").unwrap().is_none(),
            "M46-01: Ownerless ambiguous `/rearm` omitting expected_generation MUST be rejected!"
        );
        assert!(
            db_h2.rearm_message_delivery_with_expected("msg_s_ambig", Some(1)).unwrap().is_some(),
            "M46-01: Explicit `/rearm` with matching expected_generation=1 MUST recover ownerless ambiguous mission!"
        );
        assert_eq!(
            sweep_replied_peer_messages(&db_h2),
            0,
            "H44-02: Skewed historical reply MUST NOT re-ack repaired staged missions!"
        );

        // -----------------------------------------------------------------------
        // H44-03: Delayed REST acknowledgement MUST NOT consume a rearmed generation!
        // -----------------------------------------------------------------------
        let snaps = db_h2.list_agent_messages_with_generation(Some("codex"), true, 20).unwrap();
        let snap_unr = snaps.iter().find(|s| s.message.id == "msg_s_unread").unwrap();
        assert_eq!(snap_unr.delivery_generation, 1, "H44-03: Snapshot MUST expose delivery_generation=1!");
        assert!(
            matches!(
                db_h2
                    .mark_agent_message_status_authorized_gen("msg_s_unread", "ack", None, None)
                    .unwrap(),
                crate::db::MarkMessageStatusOutcome::ProtectedDeliveryConflict(_)
            ),
            "H44-03: Rearmed mission (`gen=1`) MUST reject generic REST ack omitting expected_generation!"
        );
        assert!(
            matches!(
                db_h2
                    .mark_agent_message_status_authorized_gen("msg_s_unread", "ack", None, Some(0))
                    .unwrap(),
                crate::db::MarkMessageStatusOutcome::ProtectedDeliveryConflict(_)
            ),
            "H44-03: Rearmed mission (`gen=1`) MUST reject stale expected_generation=0!"
        );
        assert_eq!(
            db_h2
                .mark_agent_message_status_authorized_gen("msg_s_unread", "ack", None, Some(1))
                .unwrap(),
            crate::db::MarkMessageStatusOutcome::Updated,
            "H44-03: Matching expected_generation=1 MUST succeed!"
        );

        // -----------------------------------------------------------------------
        // M44-03: Session JSON alone (`recorded_gen = 1` OR future `recorded_gen = 2`)
        // absent from `message_deliveries` MUST NEVER resurrect a ledger reservation!
        // -----------------------------------------------------------------------
        let m3_path = base.join("m4403_no_json_resurrect.db");
        let db_m3_init = Db::open(&m3_path).unwrap();
        drop(db_m3_init);
        {
            let raw = rusqlite::Connection::open(&m3_path).unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, rearmed_at_ns, rearm_after_rowid, delivery_generation)
                 VALUES ('msg_m4403', 'claude', 'codex', 'M4403Proj', 'Rearmed', 'b', 't', 'coordination', 'unread', ?1, ?2, ?3, 1, 1)",
                rusqlite::params![t_m, t_m_ns, t_rearm_ns],
            )
            .unwrap();
            // Session 1 has matching gen=1 in JSON but NO `message_deliveries` row
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, created_at, started_at, delivered_msg_ids, delivered_msg_generations, delivery_trusted, execution_started)
                 VALUES ('ses_json_gen1', 'codex', 'claude', '/tmp/r', 'M4403Proj', 'G1', 'p', 'antigravity_queue', 'failed', ?1, ?1, '[\"msg_m4403\"]', '{\"msg_m4403\":1}', 1, 1)",
                rusqlite::params![t_sess],
            )
            .unwrap();
            // Session 2 has impossible future gen=2 in JSON and NO `message_deliveries` row
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, created_at, started_at, delivered_msg_ids, delivered_msg_generations, delivery_trusted, execution_started)
                 VALUES ('ses_json_gen2', 'codex', 'claude', '/tmp/r', 'M4403Proj', 'G2', 'p', 'antigravity_queue', 'failed', ?1, ?1, '[\"msg_m4403\"]', '{\"msg_m4403\":2}', 1, 1)",
                rusqlite::params![t_sess],
            )
            .unwrap();
        }
        let db_m3 = Db::open(&m3_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&m3_path).unwrap();
            let md_opt: Option<String> = raw
                .query_row(
                    "SELECT session_id FROM message_deliveries WHERE msg_id = 'msg_m4403'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .unwrap();
            assert_eq!(
                md_opt, None,
                "M44-03: Absent ledger owners with JSON gen=1 or future gen=2 MUST NEVER recreate message_deliveries!"
            );
            for sid in ["ses_json_gen1", "ses_json_gen2"] {
                let (ids, gens): (String, String) = raw
                    .query_row(
                        "SELECT delivered_msg_ids, delivered_msg_generations FROM spawned_sessions WHERE id = ?1",
                        rusqlite::params![sid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .unwrap();
                assert_eq!((ids.as_str(), gens.as_str()), ("[]", "{}"), "M44-03: {sid} MUST be stripped!");
            }
        }

        drop(db_h1);
        drop(db_h2);
        drop(db_m3);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Cycle 46 hardening regression suite closing EVERY Cycle 45 Codex audit finding:
    /// - H45-01 A: Direct Cycle 42 -> Cycle 46 preserves legitimate `'ack'` AND preserves Cycle 42
    ///   `rearm_after_rowid` so a valid Cycle 42 post-rearm reply remains eligible!
    /// - H45-01 B: Mixed tombstone generations `[0, 2]` NEVER reopen legitimate gen-2 `'ack'`, NEVER
    ///   elevate floor, and normalize gen-0 tombstone conservatively to `1` (NOT `2`)!
    /// - H45-02 A: Staged Cycle 41 -> Cycle 43 -> Cycle 46 with a `queued` owner repairs defective
    ///   `rearm_after_rowid` BEFORE revocation so revoking the queued owner NEVER exposes skewed reply!
    /// - H45-02 B: Staged Cycle 43 resurrected failed owner with `status = 'ack'` preserves the
    ///   reservation, raises the floor, AND records explicit review evidence in `schema_meta`!
    /// - M45-03: Contradictory session JSON (`recorded_gen = 2`) against a valid protected ledger row
    ///   (`msg_gen = 1, md_gen = 1, failed_after_handoff`) PRESERVES the reservation and reconciles
    ///   session JSON to `1` (instead of deleting it!), AND a modern DB rejects stale `md_gen = 0`!
    #[tokio::test]
    async fn cycle46_h45_01_02_m45_03_hardening_suite() {
        use rusqlite::OptionalExtension;
        let base = std::env::temp_dir().join(format!(
            "equinox_c46_hardening_{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let t0 = Utc::now() - chrono::Duration::minutes(25);
        let t_m = t0.to_rfc3339();
        let t_m_ns = crate::db::parse_rfc3339_utc_nanos(&t_m).unwrap();
        let t_rearm = (t0 + chrono::Duration::minutes(2)).to_rfc3339();
        let t_rearm_ns = crate::db::parse_rfc3339_utc_nanos(&t_rearm).unwrap();
        let t_rep = (t0 + chrono::Duration::minutes(5)).to_rfc3339();
        let t_rep_ns = crate::db::parse_rfc3339_utc_nanos(&t_rep).unwrap();

        // -----------------------------------------------------------------------
        // H45-01 A: Direct Cycle 42 -> Cycle 46 MUST preserve legitimate `ack` AND
        // keep Cycle 42 `rearm_after_rowid = 1` so valid reply at rowid = 3 stays eligible!
        // -----------------------------------------------------------------------
        let c42_path = base.join("h4501a_direct_c42.db");
        {
            let raw = rusqlite::Connection::open(&c42_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE agent_messages (
                    id TEXT PRIMARY KEY, from_provider TEXT NOT NULL, to_provider TEXT NOT NULL,
                    project TEXT NOT NULL DEFAULT 'global', subject TEXT NOT NULL, body TEXT NOT NULL,
                    thread_id TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'note',
                    session_outcome TEXT, status TEXT NOT NULL DEFAULT 'unread', created_at TEXT NOT NULL,
                    checkout_canon_key TEXT, checkout_requires_git INTEGER,
                    checkout_state TEXT, created_at_ns INTEGER,
                    execution_verified INTEGER NOT NULL DEFAULT 0,
                    rearmed_at_ns INTEGER, rearm_after_rowid INTEGER
                );
                CREATE TABLE message_delivery_rearms (
                    msg_id TEXT NOT NULL, session_id TEXT NOT NULL, rearmed_at TEXT NOT NULL,
                    rearmed_at_ns INTEGER,
                    PRIMARY KEY (msg_id, session_id)
                );",
            )
            .unwrap();
            // rowid=1: legitimately acked in Cycle 42
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_state, created_at_ns, rearmed_at_ns, rearm_after_rowid)
                 VALUES ('msg_c42_acked', 'claude', 'codex', 'C42Proj', 'Acked', 'b', 't1', 'coordination', 'ack', ?1, 'alias', ?2, ?3, 1)",
                rusqlite::params![t_m, t_m_ns, t_rearm_ns],
            )
            .unwrap();
            // rowid=2: unread rearmed in Cycle 42 with authoritative floor = 2
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_state, created_at_ns, rearmed_at_ns, rearm_after_rowid)
                 VALUES ('msg_c42_unr', 'claude', 'codex', 'C42Proj', 'Unread', 'b', 't2', 'coordination', 'unread', ?1, 'alias', ?2, ?3, 2)",
                rusqlite::params![t_m, t_m_ns, t_rearm_ns],
            )
            .unwrap();
            // rowid=3: valid Cycle 42 post-rearm reply (`rowid 3 > floor 2`)!
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_state, created_at_ns)
                 VALUES ('rep_c42_valid', 'codex', 'claude', 'C42Proj', 'Done', 'b', 't3', 'note', 'unread', ?1, 'alias', ?2)",
                rusqlite::params![t_rep, t_rep_ns],
            )
            .unwrap();
            for mid in ["msg_c42_acked", "msg_c42_unr"] {
                raw.execute(
                    "INSERT INTO message_delivery_rearms (msg_id, session_id, rearmed_at, rearmed_at_ns)
                     VALUES (?1, 'ses_c42_prev', ?2, ?3)",
                    rusqlite::params![mid, t_rearm, t_rearm_ns],
                )
                .unwrap();
            }
        }
        let db_c42 = Db::open(&c42_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&c42_path).unwrap();
            let st_acked: String = raw
                .query_row("SELECT status FROM agent_messages WHERE id = 'msg_c42_acked'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(st_acked, "ack", "H45-01 A: Legitimate Cycle 42 `ack` MUST NOT be reopened!");
            let fl_unr: i64 = raw
                .query_row("SELECT rearm_after_rowid FROM agent_messages WHERE id = 'msg_c42_unr'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(fl_unr, 2, "H45-01 A: Authoritative Cycle 42 floor (2) MUST NOT be raised to 3!");
        }
        assert_eq!(
            sweep_replied_peer_messages(&db_c42),
            1,
            "H45-01 A: Valid Cycle 42 post-rearm reply (rowid=3 > floor=2) MUST still acknowledge msg_c42_unr!"
        );

        // -----------------------------------------------------------------------
        // H45-01 B: Mixed tombstone generations `[0, 2]` MUST NOT reopen gen-2 `ack`
        // AND must normalize gen-0 tombstone conservatively to `1` (NOT `2`)!
        // -----------------------------------------------------------------------
        let mix_path = base.join("h4501b_mixed_gens.db");
        {
            let raw = rusqlite::Connection::open(&mix_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE agent_messages (
                    id TEXT PRIMARY KEY, from_provider TEXT NOT NULL, to_provider TEXT NOT NULL,
                    project TEXT NOT NULL DEFAULT 'global', subject TEXT NOT NULL, body TEXT NOT NULL,
                    thread_id TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'note',
                    session_outcome TEXT, status TEXT NOT NULL DEFAULT 'unread', created_at TEXT NOT NULL,
                    checkout_canon_key TEXT, checkout_requires_git INTEGER,
                    checkout_state TEXT, created_at_ns INTEGER,
                    execution_verified INTEGER NOT NULL DEFAULT 0,
                    rearmed_at_ns INTEGER, rearm_after_rowid INTEGER,
                    delivery_generation INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE message_delivery_rearms (
                    msg_id TEXT NOT NULL, session_id TEXT NOT NULL, rearmed_at TEXT NOT NULL,
                    rearmed_at_ns INTEGER, rearmed_generation INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (msg_id, session_id)
                );",
            )
            .unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_state, created_at_ns, rearmed_at_ns, rearm_after_rowid, delivery_generation)
                 VALUES ('msg_mix_g2', 'claude', 'codex', 'MixProj', 'Mixed', 'b', 'tm', 'coordination', 'ack', ?1, 'alias', ?2, ?3, 2, 2)",
                rusqlite::params![t_m, t_m_ns, t_rearm_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_state, created_at_ns)
                 VALUES ('msg_other_row2', 'claude', 'codex', 'MixProj', 'Filler', 'b', 'tf', 'note', 'read', ?1, 'alias', ?2)",
                rusqlite::params![t_m, t_m_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_state, created_at_ns)
                 VALUES ('msg_other_row3', 'claude', 'codex', 'MixProj', 'Filler3', 'b', 'tf3', 'note', 'read', ?1, 'alias', ?2)",
                rusqlite::params![t_rep, t_rep_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_delivery_rearms (msg_id, session_id, rearmed_at, rearmed_at_ns, rearmed_generation)
                 VALUES ('msg_mix_g2', 'ses_old_g0', ?1, ?2, 0)",
                rusqlite::params![t_m, t_m_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_delivery_rearms (msg_id, session_id, rearmed_at, rearmed_at_ns, rearmed_generation)
                 VALUES ('msg_mix_g2', 'ses_new_g2', ?1, ?2, 2)",
                rusqlite::params![t_rearm, t_rearm_ns],
            )
            .unwrap();
        }
        let db_mix = Db::open(&mix_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&mix_path).unwrap();
            let (st, fl, gen_v): (String, i64, i64) = raw
                .query_row(
                    "SELECT status, rearm_after_rowid, delivery_generation FROM agent_messages WHERE id = 'msg_mix_g2'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!((st.as_str(), fl, gen_v), ("ack", 2, 2), "H45-01 B: Mixed [0,2] gen-2 ack and floor=2 MUST be preserved!");
            let old_tomb_gen: i64 = raw
                .query_row(
                    "SELECT rearmed_generation FROM message_delivery_rearms WHERE msg_id = 'msg_mix_g2' AND session_id = 'ses_old_g0'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(old_tomb_gen, 1, "H45-01 B: Historical gen-0 tombstone MUST normalize to 1, NOT overwrite to 2!");
        }

        // -----------------------------------------------------------------------
        // H45-02 A & B: Staged Cycle 41 -> Cycle 43 -> Cycle 46 with:
        // (A) Queued owner `ses_q_own` -> floor repaired BEFORE revocation -> revoking `ses_q_own`
        //     leaves floor >= skewed historical reply -> sweep returns 0!
        // (B) Questionable Cycle 43 resurrected failed owner `ses_resur_b` on `status='ack'` ->
        //     reservation preserved, floor raised, and recorded in `c46_questionable_staged_rearm_ids`!
        // -----------------------------------------------------------------------
        let h2_path = base.join("h4502_staged_with_owners.db");
        {
            let raw = rusqlite::Connection::open(&h2_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE agent_messages (
                    id TEXT PRIMARY KEY, from_provider TEXT NOT NULL, to_provider TEXT NOT NULL,
                    project TEXT NOT NULL DEFAULT 'global', subject TEXT NOT NULL, body TEXT NOT NULL,
                    thread_id TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'note',
                    session_outcome TEXT, status TEXT NOT NULL DEFAULT 'unread', created_at TEXT NOT NULL,
                    checkout_canon_key TEXT, checkout_requires_git INTEGER,
                    checkout_state TEXT, created_at_ns INTEGER,
                    execution_verified INTEGER NOT NULL DEFAULT 0,
                    rearmed_at_ns INTEGER, rearm_after_rowid INTEGER,
                    delivery_generation INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE spawned_sessions (
                    id TEXT PRIMARY KEY, target_provider TEXT NOT NULL, requested_by TEXT NOT NULL,
                    model TEXT, repo_path TEXT NOT NULL, project TEXT NOT NULL DEFAULT 'global',
                    title TEXT NOT NULL, prompt TEXT NOT NULL, mode TEXT NOT NULL DEFAULT 'cli_autonomous',
                    status TEXT NOT NULL DEFAULT 'queued', external_session_id TEXT, output_summary TEXT,
                    error TEXT, created_at TEXT NOT NULL, started_at TEXT, finished_at TEXT,
                    delivered_msg_ids TEXT NOT NULL DEFAULT '[]',
                    delivered_msg_generations TEXT NOT NULL DEFAULT '{}',
                    delivery_trusted INTEGER NOT NULL DEFAULT 0,
                    state_updated_at TEXT, checkout_canon_key TEXT, checkout_requires_git INTEGER,
                    claim_token TEXT, claim_expires_at TEXT, spawn_notification_msg_id TEXT,
                    created_at_ns INTEGER, legacy_unclaimed INTEGER NOT NULL DEFAULT 0,
                    legacy_unclaimed_verified INTEGER NOT NULL DEFAULT 0,
                    execution_started INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE message_deliveries (
                    msg_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'active',
                    updated_at TEXT NOT NULL, delivery_generation INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE message_delivery_rearms (
                    msg_id TEXT NOT NULL, session_id TEXT NOT NULL, rearmed_at TEXT NOT NULL,
                    rearmed_at_ns INTEGER, rearmed_generation INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (msg_id, session_id)
                );",
            )
            .unwrap();
            // Insert all 3 messages first, then compute Cycle 43's EXACT predecessor floor SQL (`L47-01`)!
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_state, created_at_ns, rearmed_at_ns, delivery_generation)
                 VALUES ('msg_q_staged', 'claude', 'codex', 'H4502Proj', 'Queued staged', 'b', 'tq', 'coordination', 'unread', ?1, 'alias', ?2, ?3, 1)",
                rusqlite::params![t_m, t_m_ns, t_rearm_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_state, created_at_ns, rearmed_at_ns, delivery_generation)
                 VALUES ('msg_resur_b', 'claude', 'codex', 'H4502Proj', 'Resur B', 'b', 'tb', 'coordination', 'ack', ?1, 'alias', ?2, ?3, 1)",
                rusqlite::params![t_m, t_m_ns, t_rearm_ns],
            )
            .unwrap();
            // rowid=3: skewed historical reply (`rowid=3 > 2` and `created_at_ns > rearmed_at_ns`)
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_state, created_at_ns)
                 VALUES ('rep_h4502_skew', 'codex', 'claude', 'H4502Proj', 'Skew', 'b', 'tr', 'note', 'unread', ?1, 'alias', ?2)",
                rusqlite::params![t_rep, t_rep_ns],
            )
            .unwrap();
            for mid in ["msg_q_staged", "msg_resur_b"] {
                let c43_fl: i64 = raw
                    .query_row(
                        "SELECT COALESCE(MAX(rowid), 0) FROM agent_messages
                         WHERE (created_at_ns IS NOT NULL AND created_at_ns <= ?1) OR id = ?2",
                        rusqlite::params![t_rearm_ns, mid],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(c43_fl, 2, "L47-01: Authentic Cycle 43 predecessor SQL must return 2 (< skewed rowid 3)!");
                raw.execute(
                    "UPDATE agent_messages SET rearm_after_rowid = ?2 WHERE id = ?1",
                    rusqlite::params![mid, c43_fl],
                )
                .unwrap();
                raw.execute(
                    "INSERT INTO message_delivery_rearms (msg_id, session_id, rearmed_at, rearmed_at_ns, rearmed_generation)
                     VALUES (?1, 'ses_c41_orig', ?2, ?3, 0)",
                    rusqlite::params![mid, t_rearm, t_rearm_ns],
                )
                .unwrap();
            }
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, created_at, delivered_msg_ids, delivered_msg_generations, delivery_trusted, created_at_ns)
                 VALUES ('ses_q_own', 'codex', 'claude', '/tmp/q', 'H4502Proj', 'Q', 'p', 'antigravity_queue', 'queued', ?1, '[\"msg_q_staged\"]', '{\"msg_q_staged\":1}', 0, ?2)",
                rusqlite::params![t_rep, t_rep_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_deliveries (msg_id, session_id, status, updated_at, delivery_generation)
                 VALUES ('msg_q_staged', 'ses_q_own', 'active', ?1, 1)",
                rusqlite::params![t_rep],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, external_session_id, created_at, started_at, finished_at, delivered_msg_ids, delivered_msg_generations, delivery_trusted, created_at_ns, execution_started)
                 VALUES ('ses_resur_b', 'codex', 'claude', '/tmp/q', 'H4502Proj', 'RB', 'p', 'antigravity_queue', 'failed', 'conv_rb', ?1, ?1, ?1, '[\"msg_resur_b\"]', '{\"msg_resur_b\":1}', 1, ?2, 1)",
                rusqlite::params![t_rep, t_rep_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_deliveries (msg_id, session_id, status, updated_at, delivery_generation)
                 VALUES ('msg_resur_b', 'ses_resur_b', 'failed_after_handoff', ?1, 1)",
                rusqlite::params![t_rep],
            )
            .unwrap();
        }
        let db_h2 = Db::open(&h2_path).unwrap();
        // Now revoke `ses_q_own` (simulating prelaunch failure / queue expiration AFTER migration!)
        let _ = db_h2
            .fail_prelaunch_session_atomic("ses_q_own", None, Some("expired".into()), &Utc::now().to_rfc3339())
            .unwrap();
        // Reopen again to confirm stability & idempotence!
        drop(db_h2);
        let db_h2 = Db::open(&h2_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&h2_path).unwrap();
            let fl_q: i64 = raw
                .query_row("SELECT rearm_after_rowid FROM agent_messages WHERE id = 'msg_q_staged'", [], |r| r.get(0))
                .unwrap();
            assert!(fl_q >= 3, "H45-02 A: Floor MUST have been repaired >= 3 BEFORE queued owner revocation (got {fl_q})!");
            let md_b: Option<String> = raw
                .query_row("SELECT status FROM message_deliveries WHERE msg_id = 'msg_resur_b'", [], |r| r.get(0))
                .optional()
                .unwrap();
            assert_eq!(md_b.as_deref(), Some("failed_after_handoff"), "H45-02 B: Resurrected failed reservation MUST stay preserved!");
            let q_meta: String = raw
                .query_row(
                    "SELECT value FROM schema_meta WHERE key = 'c46_questionable_staged_rearm_ids'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(q_meta.contains("msg_resur_b"), "H45-02 B: Questionable staged owner MUST be flagged in schema_meta! Got: {q_meta}");
        }
        assert_eq!(
            sweep_replied_peer_messages(&db_h2),
            0,
            "H45-02 A: After revoking queued owner, skewed historical reply MUST STILL be blocked!"
        );

        // -----------------------------------------------------------------------
        // M45-03: Contradictory session JSON (`recorded_gen = 2`) on valid protected ledger
        // row (`msg_gen = 1, md_gen = 1, failed_after_handoff`) MUST preserve reservation &
        // reconcile session JSON to `1`, while modern DB rejects stale `md_gen = 0`!
        // -----------------------------------------------------------------------
        let m3_path = base.join("m4503_meta_conflict.db");
        let db_m3_init = Db::open(&m3_path).unwrap();
        drop(db_m3_init);
        {
            let raw = rusqlite::Connection::open(&m3_path).unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, rearmed_at_ns, rearm_after_rowid, delivery_generation)
                 VALUES ('msg_conflict_fh', 'claude', 'codex', 'M4503Proj', 'Conflict FH', 'b', 't1', 'coordination', 'unread', ?1, ?2, ?3, 1, 1)",
                rusqlite::params![t_m, t_m_ns, t_rearm_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, external_session_id, created_at, started_at, finished_at, delivered_msg_ids, delivered_msg_generations, delivery_trusted, execution_started)
                 VALUES ('ses_conflict_fh', 'codex', 'claude', '/tmp/m', 'M4503Proj', 'CFH', 'p', 'antigravity_queue', 'failed', 'conv_c', ?1, ?1, ?1, '[\"msg_conflict_fh\"]', '{\"msg_conflict_fh\":2}', 1, 1)",
                rusqlite::params![t_rep],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_deliveries (msg_id, session_id, status, updated_at, delivery_generation)
                 VALUES ('msg_conflict_fh', 'ses_conflict_fh', 'failed_after_handoff', ?1, 1)",
                rusqlite::params![t_rep],
            )
            .unwrap();
            // Stale `md_gen = 0` on a modern DB (`!added_md_generation`) MUST be rejected!
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, rearmed_at_ns, rearm_after_rowid, delivery_generation)
                 VALUES ('msg_stale_md0', 'claude', 'codex', 'M4503Proj', 'Stale md0', 'b', 't2', 'coordination', 'unread', ?1, ?2, ?3, 2, 1)",
                rusqlite::params![t_m, t_m_ns, t_rearm_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, external_session_id, created_at, started_at, finished_at, delivered_msg_ids, delivered_msg_generations, delivery_trusted, execution_started)
                 VALUES ('ses_stale_md0', 'codex', 'claude', '/tmp/m', 'M4503Proj', 'SM0', 'p', 'antigravity_queue', 'failed', 'conv_s', ?1, ?1, ?1, '[\"msg_stale_md0\"]', '{\"msg_stale_md0\":1}', 1, 1)",
                rusqlite::params![t_rep],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_deliveries (msg_id, session_id, status, updated_at, delivery_generation)
                 VALUES ('msg_stale_md0', 'ses_stale_md0', 'failed_after_handoff', ?1, 0)",
                rusqlite::params![t_rep],
            )
            .unwrap();
        }
        let db_m3 = Db::open(&m3_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&m3_path).unwrap();
            let cfh_md: Option<(String, String, i64)> = raw
                .query_row(
                    "SELECT session_id, status, delivery_generation FROM message_deliveries WHERE msg_id = 'msg_conflict_fh'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .unwrap();
            assert_eq!(
                cfh_md,
                Some(("ses_conflict_fh".into(), "failed_after_handoff".into(), 1)),
                "M45-03: Valid protected ledger row MUST be preserved despite contradictory session JSON!"
            );
            let cfh_gens: String = raw
                .query_row(
                    "SELECT delivered_msg_generations FROM spawned_sessions WHERE id = 'ses_conflict_fh'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(
                cfh_gens.contains("\"msg_conflict_fh\":1"),
                "M45-03: Session JSON MUST be reconciled to authoritative ledger gen 1! Got: {cfh_gens}"
            );
            let q_conf: String = raw
                .query_row(
                    "SELECT value FROM schema_meta WHERE key = 'c46_quarantined_metadata_conflicts'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(q_conf.contains("msg_conflict_fh"));
            let stale_md0: Option<String> = raw
                .query_row(
                    "SELECT session_id FROM message_deliveries WHERE msg_id = 'msg_stale_md0'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .unwrap();
            assert_eq!(
                stale_md0, None,
                "M45-03: Modern DB MUST NOT promote stale md_gen=0 ledger row into generation 1!"
            );
        }

        drop(db_c42);
        drop(db_mix);
        drop(db_h2);
        drop(db_m3);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Cycle 47 hardening regression suite closing EVERY Cycle 46 Codex audit finding:
    /// - H46-01: Staged `41->42->43->47` (`unverified_c40_c41_upgrade`) AND `38->42->43->47`
    ///   (`verified_pre_c38`) with legitimate Cycle 42 `'ack'` + floor=1 NEVER silently reopen!
    ///   Preserves `status='ack'`, `floor=1`, `rearm_provenance='staged_unverified'`, and state-bound
    ///   `c47_ambiguous_legacy_rearms` evidence; Watchdog does NOT duplicate-dispatch!
    /// - H46-02: Intermediate Cycle 45 DB (`rearm_reconciliation_version = 'c45_authoritative'`,
    ///   tombstones ALREADY normalized to `rearmed_generation = 1`) with `queued` owner on defective
    ///   Cycle 43 floor AND resurrected failed owner on `'ack'` repairs `msg_q_c45` floor BEFORE
    ///   revocation AND preserves `msg_resur_c45` with review evidence!
    /// - M46-01: Ownerless ambiguous legacy `/rearm` REQUIRES matching `expected_generation`, is
    ///   IMMEDIATELY invalidated by a subsequent legitimate ack (`read -> ack`), and succeeds cleanly
    ///   on an un-acked ambiguous row with matching `expected_generation`!
    /// - M46-03: Ordinary generation-zero (`msg_gen=0`) missions with corrupt `delivered_msg_generations`
    ///   (`{"m":2}`) keep `md_gen == 0` (both existing ledger row AND backfilled session!), reconcile
    ///   session JSON to `0`, and record both in `c46_quarantined_metadata_conflicts`!
    /// - L46-01: Authentic Cycle 43 predecessor SQL + complete recovery snapshot equality across reopens!
    #[tokio::test]
    async fn cycle47_h46_01_02_m46_01_03_l46_01_hardening_suite() {
        use rusqlite::OptionalExtension;
        let base = std::env::temp_dir().join(format!(
            "equinox_c47_hardening_{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let (tx, _rx) = broadcast::channel::<String>(16);
        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        cfg.providers.claude_bin = "__nonexistent_claude_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let _ = set_auto_wake_enabled(true);

        let t0 = Utc::now() - chrono::Duration::minutes(20);
        let t_m = t0.to_rfc3339();
        let t_m_ns = crate::db::parse_rfc3339_utc_nanos(&t_m).unwrap();
        let t_rearm = (t0 + chrono::Duration::minutes(2)).to_rfc3339();
        let t_rearm_ns = crate::db::parse_rfc3339_utc_nanos(&t_rearm).unwrap();
        let t_rep = (t0 + chrono::Duration::minutes(6)).to_rfc3339();
        let t_rep_ns = crate::db::parse_rfc3339_utc_nanos(&t_rep).unwrap();

        // -----------------------------------------------------------------------
        // H46-01 + L47-02: ALL THREE distinct historical provenances (`verified_pre_c38`,
        // `verified_post_c38`, and `unverified_c40_c41_upgrade`) with legitimate Cycle 42 `'ack'`
        // + floor=1 MUST NOT silently reopen!
        // -----------------------------------------------------------------------
        for (tag, prov) in [
            ("pre38_42_43_48", "verified_pre_c38"),
            ("38_42_43_48", "verified_post_c38"),
            ("41_42_43_48", "unverified_c40_c41_upgrade"),
        ] {
            let p = base.join(format!("h4601_{tag}.db"));
            let repo = base.join(format!("RepoH4601_{tag}"));
            std::fs::create_dir_all(&repo).unwrap();
            let repo_s = repo.to_string_lossy().to_string();
            let (ck, _) = crate::config::snapshot_checkout_identity_strict(&repo_s).unwrap();
            {
                let raw = rusqlite::Connection::open(&p).unwrap();
                raw.execute_batch(
                    "CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at TEXT NOT NULL);
                     CREATE TABLE agent_messages (
                        id TEXT PRIMARY KEY, from_provider TEXT NOT NULL, to_provider TEXT NOT NULL,
                        project TEXT NOT NULL DEFAULT 'global', subject TEXT NOT NULL, body TEXT NOT NULL,
                        thread_id TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'note',
                        session_outcome TEXT, status TEXT NOT NULL DEFAULT 'unread', created_at TEXT NOT NULL,
                        checkout_canon_key TEXT, checkout_requires_git INTEGER,
                        checkout_state TEXT, created_at_ns INTEGER,
                        execution_verified INTEGER NOT NULL DEFAULT 0,
                        rearmed_at_ns INTEGER, rearm_after_rowid INTEGER,
                        delivery_generation INTEGER NOT NULL DEFAULT 0
                     );
                     CREATE TABLE message_delivery_rearms (
                        msg_id TEXT NOT NULL, session_id TEXT NOT NULL, rearmed_at TEXT NOT NULL,
                        rearmed_at_ns INTEGER, rearmed_generation INTEGER NOT NULL DEFAULT 0,
                        PRIMARY KEY (msg_id, session_id)
                     );",
                )
                .unwrap();
                raw.execute(
                    "INSERT INTO schema_meta (key, value, updated_at) VALUES ('legacy_unclaimed_provenance', ?1, ?2)",
                    rusqlite::params![prov, t_m],
                )
                .unwrap();
                // rowid=1: legitimate Cycle 42 `'ack'` with Cycle 42 floor=1
                raw.execute(
                    "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_canon_key, checkout_requires_git, checkout_state, created_at_ns, rearmed_at_ns, rearm_after_rowid, delivery_generation)
                     VALUES ('msg_c42_legit_ack', 'claude', 'codex', ?1, 'Legit C42 ack', 'b', 't1', 'coordination', 'ack', ?2, ?3, 0, 'resolved', ?4, ?5, 1, 1)",
                    rusqlite::params![repo_s, t_m, ck, t_m_ns, t_rearm_ns],
                )
                .unwrap();
                // rowid=2: subsequent message in the DB
                raw.execute(
                    "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_canon_key, checkout_requires_git, checkout_state, created_at_ns)
                     VALUES ('msg_later_row2', 'claude', 'codex', ?1, 'Later note', 'b', 't2', 'note', 'read', ?2, ?3, 0, 'resolved', ?4)",
                    rusqlite::params![repo_s, t_rep, ck, t_rep_ns],
                )
                .unwrap();
                raw.execute(
                    "INSERT INTO message_delivery_rearms (msg_id, session_id, rearmed_at, rearmed_at_ns, rearmed_generation)
                     VALUES ('msg_c42_legit_ack', 'ses_c42_prev', ?1, ?2, 0)",
                    rusqlite::params![t_rearm, t_rearm_ns],
                )
                .unwrap();
            }
            let db = Db::open(&p).unwrap();
            {
                let raw = rusqlite::Connection::open(&p).unwrap();
                let (st, fl, gen_v, rprov): (String, i64, i64, Option<String>) = raw
                    .query_row(
                        "SELECT status, rearm_after_rowid, delivery_generation, rearm_provenance
                         FROM agent_messages WHERE id = 'msg_c42_legit_ack'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .unwrap();
                assert_eq!(
                    (st.as_str(), fl, gen_v, rprov.as_deref()),
                    ("ack", 1, 1, Some("staged_unverified")),
                    "H46-01 ({tag}): Legitimate Cycle 42 `ack` MUST NOT be reopened!"
                );
            }
            db.record_known_checkout(&repo_s, Some("RepoH4601")).unwrap();
            run_watchdog_patrol_once(&db, &cfg, &engine, &tx).await;
            assert_eq!(
                db.list_spawned_sessions(10).unwrap().len(),
                0,
                "H46-01 ({tag}): Watchdog MUST NOT duplicate-dispatch preserved Cycle 42 `ack`!"
            );
        }

        // -----------------------------------------------------------------------
        // H46-02: Intermediate Cycle 45 DB (`rearm_reconciliation_version = 'c45_authoritative'`,
        // tombstones ALREADY normalized to `rearmed_generation = 1`) with:
        // - `msg_q_c45` (`status='unread'`, queued owner `ses_q_c45`, defective Cycle 43 floor=2 < skewed rowid=3)
        // - `msg_resur_c45` (`status='ack'`, resurrected failed owner `ses_resur_c45`)
        // -----------------------------------------------------------------------
        let c45_path = base.join("h4602_intermediate_c45.db");
        {
            let raw = rusqlite::Connection::open(&c45_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at TEXT NOT NULL);
                 CREATE TABLE agent_messages (
                    id TEXT PRIMARY KEY, from_provider TEXT NOT NULL, to_provider TEXT NOT NULL,
                    project TEXT NOT NULL DEFAULT 'global', subject TEXT NOT NULL, body TEXT NOT NULL,
                    thread_id TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'note',
                    session_outcome TEXT, status TEXT NOT NULL DEFAULT 'unread', created_at TEXT NOT NULL,
                    checkout_canon_key TEXT, checkout_requires_git INTEGER,
                    checkout_state TEXT, created_at_ns INTEGER,
                    execution_verified INTEGER NOT NULL DEFAULT 0,
                    rearmed_at_ns INTEGER, rearm_after_rowid INTEGER,
                    delivery_generation INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE TABLE spawned_sessions (
                    id TEXT PRIMARY KEY, target_provider TEXT NOT NULL, requested_by TEXT NOT NULL,
                    model TEXT, repo_path TEXT NOT NULL, project TEXT NOT NULL DEFAULT 'global',
                    title TEXT NOT NULL, prompt TEXT NOT NULL, mode TEXT NOT NULL DEFAULT 'cli_autonomous',
                    status TEXT NOT NULL DEFAULT 'queued', external_session_id TEXT, output_summary TEXT,
                    error TEXT, created_at TEXT NOT NULL, started_at TEXT, finished_at TEXT,
                    delivered_msg_ids TEXT NOT NULL DEFAULT '[]',
                    delivered_msg_generations TEXT NOT NULL DEFAULT '{}',
                    delivery_trusted INTEGER NOT NULL DEFAULT 0,
                    state_updated_at TEXT, checkout_canon_key TEXT, checkout_requires_git INTEGER,
                    claim_token TEXT, claim_expires_at TEXT, spawn_notification_msg_id TEXT,
                    created_at_ns INTEGER, legacy_unclaimed INTEGER NOT NULL DEFAULT 0,
                    legacy_unclaimed_verified INTEGER NOT NULL DEFAULT 0,
                    execution_started INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE TABLE message_deliveries (
                    msg_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'active',
                    updated_at TEXT NOT NULL, delivery_generation INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE TABLE message_delivery_rearms (
                    msg_id TEXT NOT NULL, session_id TEXT NOT NULL, rearmed_at TEXT NOT NULL,
                    rearmed_at_ns INTEGER, rearmed_generation INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (msg_id, session_id)
                 );",
            )
            .unwrap();
            // Mark exact Cycle 45 state: `rearm_reconciliation_version = 'c45_authoritative'`
            // and `legacy_unclaimed_provenance = 'unverified_c40_c41_upgrade'`, with tombstones ALREADY at gen=1!
            raw.execute(
                "INSERT INTO schema_meta (key, value, updated_at) VALUES ('rearm_reconciliation_version', 'c45_authoritative', ?1)",
                rusqlite::params![t_rearm],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO schema_meta (key, value, updated_at) VALUES ('legacy_unclaimed_provenance', 'unverified_c40_c41_upgrade', ?1)",
                rusqlite::params![t_rearm],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_state, created_at_ns, rearmed_at_ns, delivery_generation)
                 VALUES ('msg_q_c45', 'claude', 'codex', 'H4602Proj', 'Queued C45', 'b', 'tq', 'coordination', 'unread', ?1, 'alias', ?2, ?3, 1)",
                rusqlite::params![t_m, t_m_ns, t_rearm_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_state, created_at_ns, rearmed_at_ns, delivery_generation)
                 VALUES ('msg_resur_c45', 'claude', 'codex', 'H4602Proj', 'Resur C45', 'b', 'tr', 'coordination', 'ack', ?1, 'alias', ?2, ?3, 1)",
                rusqlite::params![t_m, t_m_ns, t_rearm_ns],
            )
            .unwrap();
            // rowid=3: skewed historical reply (`created_at_ns > rearmed_at_ns`)
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_state, created_at_ns)
                 VALUES ('rep_c45_skew', 'codex', 'claude', 'H4602Proj', 'Skew C45', 'b', 'ts', 'note', 'unread', ?1, 'alias', ?2)",
                rusqlite::params![t_rep, t_rep_ns],
            )
            .unwrap();
            for mid in ["msg_q_c45", "msg_resur_c45"] {
                // Authentic Cycle 43 floor SQL (yields 2, below skewed reply rowid=3!)
                let c43_fl: i64 = raw
                    .query_row(
                        "SELECT COALESCE(MAX(rowid), 0) FROM agent_messages
                         WHERE (created_at_ns IS NOT NULL AND created_at_ns <= ?1) OR id = ?2",
                        rusqlite::params![t_rearm_ns, mid],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(c43_fl, 2);
                raw.execute(
                    "UPDATE agent_messages SET rearm_after_rowid = ?2 WHERE id = ?1",
                    rusqlite::params![mid, c43_fl],
                )
                .unwrap();
                // Tombstone ALREADY normalized to `rearmed_generation = 1` by Cycle 45!
                raw.execute(
                    "INSERT INTO message_delivery_rearms (msg_id, session_id, rearmed_at, rearmed_at_ns, rearmed_generation)
                     VALUES (?1, 'ses_c41_orig', ?2, ?3, 1)",
                    rusqlite::params![mid, t_rearm, t_rearm_ns],
                )
                .unwrap();
            }
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, created_at, delivered_msg_ids, delivered_msg_generations, delivery_trusted, created_at_ns)
                 VALUES ('ses_q_c45', 'codex', 'claude', '/tmp/q45', 'H4602Proj', 'Q45', 'p', 'antigravity_queue', 'queued', ?1, '[\"msg_q_c45\"]', '{\"msg_q_c45\":1}', 0, ?2)",
                rusqlite::params![t_rep, t_rep_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_deliveries (msg_id, session_id, status, updated_at, delivery_generation)
                 VALUES ('msg_q_c45', 'ses_q_c45', 'active', ?1, 1)",
                rusqlite::params![t_rep],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, external_session_id, created_at, started_at, finished_at, delivered_msg_ids, delivered_msg_generations, delivery_trusted, created_at_ns, execution_started)
                 VALUES ('ses_resur_c45', 'codex', 'claude', '/tmp/q45', 'H4602Proj', 'R45', 'p', 'antigravity_queue', 'failed', 'conv_r45', ?1, ?1, ?1, '[\"msg_resur_c45\"]', '{\"msg_resur_c45\":1}', 1, ?2, 1)",
                rusqlite::params![t_rep, t_rep_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_deliveries (msg_id, session_id, status, updated_at, delivery_generation)
                 VALUES ('msg_resur_c45', 'ses_resur_c45', 'failed_after_handoff', ?1, 1)",
                rusqlite::params![t_rep],
            )
            .unwrap();
        }
        let db_c45 = Db::open(&c45_path).unwrap();
        // Revoke `ses_q_c45` AFTER migration -> floor MUST ALREADY be >= 3!
        let _ = db_c45
            .fail_prelaunch_session_atomic("ses_q_c45", None, Some("expired".into()), &Utc::now().to_rfc3339())
            .unwrap();
        {
            let raw = rusqlite::Connection::open(&c45_path).unwrap();
            let (fl_q, prov_q): (i64, Option<String>) = raw
                .query_row(
                    "SELECT rearm_after_rowid, rearm_provenance FROM agent_messages WHERE id = 'msg_q_c45'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert!(fl_q >= 3, "H46-02: Intermediate Cycle 45 queued-owner floor MUST be repaired >= 3 (got {fl_q})!");
            assert_eq!(prov_q.as_deref(), Some("c47_staged_floor_repaired"));
            let md_r: Option<String> = raw
                .query_row("SELECT status FROM message_deliveries WHERE msg_id = 'msg_resur_c45'", [], |r| r.get(0))
                .optional()
                .unwrap();
            assert_eq!(md_r.as_deref(), Some("failed_after_handoff"), "H46-02: Resurrected failed reservation MUST be preserved!");
            let q_meta: String = raw
                .query_row("SELECT value FROM schema_meta WHERE key = 'c46_questionable_staged_rearm_ids'", [], |r| r.get(0))
                .unwrap();
            assert!(q_meta.contains("msg_resur_c45"), "H46-02: Questionable staged owner MUST be logged! Got: {q_meta}");
        }
        assert_eq!(
            sweep_replied_peer_messages(&db_c45),
            0,
            "H46-02: After revoking queued owner from Cycle 45 DB, skewed reply MUST STILL be blocked!"
        );

        // -----------------------------------------------------------------------
        // M46-01: State-bound ownerless ambiguous `/rearm` MUST require `expected_generation`,
        // invalidate immediately upon legitimate ack (`read -> ack`), and recover un-acked row!
        // -----------------------------------------------------------------------
        let m1_path = base.join("m4601_state_bound_rearm.db");
        {
            let raw = rusqlite::Connection::open(&m1_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE agent_messages (
                    id TEXT PRIMARY KEY, from_provider TEXT NOT NULL, to_provider TEXT NOT NULL,
                    project TEXT NOT NULL DEFAULT 'global', subject TEXT NOT NULL, body TEXT NOT NULL,
                    thread_id TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'note',
                    session_outcome TEXT, status TEXT NOT NULL DEFAULT 'unread', created_at TEXT NOT NULL,
                    checkout_canon_key TEXT, checkout_requires_git INTEGER,
                    checkout_state TEXT, created_at_ns INTEGER,
                    execution_verified INTEGER NOT NULL DEFAULT 0,
                    rearmed_at_ns INTEGER, rearm_after_rowid INTEGER,
                    delivery_generation INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE TABLE message_delivery_rearms (
                    msg_id TEXT NOT NULL, session_id TEXT NOT NULL, rearmed_at TEXT NOT NULL,
                    rearmed_at_ns INTEGER, rearmed_generation INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (msg_id, session_id)
                 );",
            )
            .unwrap();
            for (mid, subj) in [("msg_amb_ack", "Will ack"), ("msg_amb_rec", "Will recover")] {
                raw.execute(
                    "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_state, created_at_ns, rearmed_at_ns, rearm_after_rowid, delivery_generation)
                     VALUES (?1, 'claude', 'codex', 'M4601Proj', ?2, 'b', 't', 'coordination', 'read', ?3, 'alias', ?4, ?5, 1, 1)",
                    rusqlite::params![mid, subj, t_m, t_m_ns, t_rearm_ns],
                )
                .unwrap();
                raw.execute(
                    "INSERT INTO message_delivery_rearms (msg_id, session_id, rearmed_at, rearmed_at_ns, rearmed_generation)
                     VALUES (?1, 'ses_c41', ?2, ?3, 0)",
                    rusqlite::params![mid, t_rearm, t_rearm_ns],
                )
                .unwrap();
            }
        }
        let db_m1 = Db::open(&m1_path).unwrap();
        // Omitting or mismatching `expected_generation` MUST fail closed!
        assert!(
            !rearm_message_delivery_and_clear_watchdog_with_expected(&db_m1, &tx, "msg_amb_ack", None).unwrap(),
            "M46-01: Omitting expected_generation on ownerless ambiguous row MUST reject!"
        );
        assert!(
            !rearm_message_delivery_and_clear_watchdog_with_expected(&db_m1, &tx, "msg_amb_ack", Some(99)).unwrap(),
            "M46-01: Mismatched expected_generation MUST reject!"
        );
        // Legitimate ack (`read -> ack` with expected_generation=1) MUST immediately invalidate ambiguity!
        assert_eq!(
            db_m1
                .mark_agent_message_status_authorized_gen("msg_amb_ack", "ack", None, Some(1))
                .unwrap(),
            crate::db::MarkMessageStatusOutcome::Updated
        );
        assert!(
            !rearm_message_delivery_and_clear_watchdog_with_expected(&db_m1, &tx, "msg_amb_ack", Some(1)).unwrap(),
            "M46-01: Delayed `/rearm` after legitimate ack MUST be rejected!"
        );
        // Un-acked `msg_amb_rec` with matching `expected_generation=1` MUST recover cleanly!
        assert!(
            rearm_message_delivery_and_clear_watchdog_with_expected(&db_m1, &tx, "msg_amb_rec", Some(1)).unwrap(),
            "M46-01: Matching expected_generation=1 on unchanged ownerless ambiguous row MUST succeed!"
        );
        {
            let raw = rusqlite::Connection::open(&m1_path).unwrap();
            let (st, gen_v, prov): (String, i64, Option<String>) = raw
                .query_row(
                    "SELECT status, delivery_generation, rearm_provenance FROM agent_messages WHERE id = 'msg_amb_rec'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!((st.as_str(), gen_v, prov.as_deref()), ("unread", 2, Some("authoritative")));
            let amb_after: String = raw
                .query_row("SELECT value FROM schema_meta WHERE key = 'c47_ambiguous_legacy_rearms'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(amb_after, "[]", "M46-01: Both acked and rearmed records MUST be cleared from c47_ambiguous_legacy_rearms!");
        }

        // -----------------------------------------------------------------------
        // M46-03: Ordinary generation-zero (`msg_gen = 0`) deliveries with corrupt session JSON
        // (`{"m":2}`) MUST preserve `md_gen = 0` (existing ledger AND backfilled session!),
        // reconcile session JSON to `0`, and record conflicts in `schema_meta`!
        // -----------------------------------------------------------------------
        let m3_path = base.join("m4603_gen0_json_conflict.db");
        let db_m3_init = Db::open(&m3_path).unwrap();
        drop(db_m3_init);
        {
            let raw = rusqlite::Connection::open(&m3_path).unwrap();
            // Case A: existing ledger row (`md_gen = 0`) with corrupt session JSON `{"msg_g0_conf":2}`
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, delivery_generation)
                 VALUES ('msg_g0_conf', 'claude', 'codex', 'M4603Proj', 'Gen0 Conf', 'b', 't1', 'coordination', 'unread', ?1, ?2, 0)",
                rusqlite::params![t_m, t_m_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, external_session_id, created_at, started_at, finished_at, delivered_msg_ids, delivered_msg_generations, delivery_trusted, execution_started)
                 VALUES ('ses_g0_conf', 'codex', 'claude', '/tmp/g0', 'M4603Proj', 'G0C', 'p', 'antigravity_queue', 'failed', 'conv_g0c', ?1, ?1, ?1, '[\"msg_g0_conf\"]', '{\"msg_g0_conf\":2}', 1, 1)",
                rusqlite::params![t_rep],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_deliveries (msg_id, session_id, status, updated_at, delivery_generation)
                 VALUES ('msg_g0_conf', 'ses_g0_conf', 'failed_after_handoff', ?1, 0)",
                rusqlite::params![t_rep],
            )
            .unwrap();
            // Case B: backfilled generation-zero session (NO prior ledger row) with corrupt JSON `{"msg_g0_bf":2}`
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, delivery_generation)
                 VALUES ('msg_g0_bf', 'claude', 'codex', 'M4603Proj', 'Gen0 BF', 'b', 't2', 'coordination', 'unread', ?1, ?2, 0)",
                rusqlite::params![t_m, t_m_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, external_session_id, created_at, started_at, finished_at, delivered_msg_ids, delivered_msg_generations, delivery_trusted, execution_started)
                 VALUES ('ses_g0_bf', 'codex', 'claude', '/tmp/g0', 'M4603Proj', 'G0B', 'p', 'antigravity_queue', 'failed', 'conv_g0b', ?1, ?1, ?1, '[\"msg_g0_bf\"]', '{\"msg_g0_bf\":2}', 1, 1)",
                rusqlite::params![t_rep],
            )
            .unwrap();
        }
        let db_m3 = Db::open(&m3_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&m3_path).unwrap();
            for (mid, sid) in [("msg_g0_conf", "ses_g0_conf"), ("msg_g0_bf", "ses_g0_bf")] {
                let md_row: Option<(String, String, i64)> = raw
                    .query_row(
                        "SELECT session_id, status, delivery_generation FROM message_deliveries WHERE msg_id = ?1",
                        rusqlite::params![mid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .unwrap();
                assert_eq!(
                    md_row,
                    Some((sid.into(), "failed_after_handoff".into(), 0)),
                    "M46-03: Ordinary gen-0 mission {mid} MUST preserve/backfill ledger delivery_generation=0!"
                );
                let s_gens: String = raw
                    .query_row(
                        "SELECT delivered_msg_generations FROM spawned_sessions WHERE id = ?1",
                        rusqlite::params![sid],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert!(
                    s_gens.contains(&format!("\"{mid}\":0")),
                    "M46-03: Corrupt session JSON for {mid} MUST be reconciled to 0! Got: {s_gens}"
                );
            }
            let q_conf: String = raw
                .query_row("SELECT value FROM schema_meta WHERE key = 'c46_quarantined_metadata_conflicts'", [], |r| r.get(0))
                .unwrap();
            assert!(
                q_conf.contains("msg_g0_conf") && q_conf.contains("msg_g0_bf"),
                "M46-03: Both ordinary gen-0 conflicts MUST be recorded! Got: {q_conf}"
            );
        }

        drop(db_c45);
        drop(db_m1);
        drop(db_m3);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Cycle 48 hardening regression suite closing EVERY Cycle 47 Codex audit finding:
    /// - H47-01: `41->42->48` (Cycle 42 schema with NULL `rearm_after_rowid` + legitimate Cycle 42
    ///   `'ack'`) MUST NOT silently reopen! Preserves `'ack'`, installs conservative floor, stamps
    ///   `'staged_unverified'`, and Watchdog does NOT dispatch!
    /// - H47-02: Explicit Cycle 43/44 gen-1 rearms (`rearm_recon_ver = None`, `rearmed_generation = 1`)
    ///   AND already-repaired Cycle 45 ownerless unread rearms PRESERVE their authentic floor so
    ///   legitimate post-rearm replies survive migration (`sweep_replied_peer_messages == 1`)!
    /// - H47-03: Generic PATCH rejects arbitrary status strings AND rejects `ack, gen 1 -> unread`
    ///   so delayed gen-1 acknowledgements can NEVER consume a reopened mission!
    /// - M47-04: Malformed (`"{not_json"`) and mixed-type (`"[123, null, \"m\"]"`, `{"m":"bad"}`)
    ///   session metadata NEVER deletes protected reservations — reconstructs valid JSON and logs
    ///   quarantine evidence in `c46_quarantined_metadata_conflicts`!
    /// - M47-05: Protected `/rearm` spanning two consecutive failures rejects generationless delayed
    ///   retries once `delivery_generation > 0`, succeeding ONLY with matching `expected_generation`!
    #[tokio::test]
    async fn cycle48_h47_01_03_m47_04_05_hardening_suite() {
        use rusqlite::OptionalExtension;
        let base = std::env::temp_dir().join(format!(
            "equinox_c48_hardening_{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let (tx, _rx) = broadcast::channel::<String>(16);
        let mut cfg = EquinoxConfig::default();
        cfg.providers.codex_bin = "__nonexistent_codex_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        cfg.providers.claude_bin = "__nonexistent_claude_bin_for_test__".into();
        cfg.providers.gemini_bin = "__nonexistent_gemini_bin_for_test__".into();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let _ = set_auto_wake_enabled(true);

        let t0 = Utc::now() - chrono::Duration::minutes(20);
        let t_m = t0.to_rfc3339();
        let t_m_ns = crate::db::parse_rfc3339_utc_nanos(&t_m).unwrap();
        let t_rearm = (t0 + chrono::Duration::minutes(2)).to_rfc3339();
        let t_rearm_ns = crate::db::parse_rfc3339_utc_nanos(&t_rearm).unwrap();
        let t_rep = (t0 + chrono::Duration::minutes(5)).to_rfc3339();
        let t_rep_ns = crate::db::parse_rfc3339_utc_nanos(&t_rep).unwrap();

        // -----------------------------------------------------------------------
        // H47-01: `41 -> 42 -> 48` (Cycle 42 schema already has `rearm_after_rowid` column,
        // but NULL on a Cycle 41 tombstone row legitimately acked under Cycle 42!)
        // MUST preserve `status = 'ack'`, install conservative floor = 2, stamp `staged_unverified`,
        // record state-bound evidence, and NOT duplicate-dispatch via Watchdog!
        // -----------------------------------------------------------------------
        let h1_path = base.join("h4701_41_42_48_null_floor.db");
        let repo_h1 = base.join("RepoH4701");
        std::fs::create_dir_all(&repo_h1).unwrap();
        let repo_h1_s = repo_h1.to_string_lossy().to_string();
        let (ck_h1, _) = crate::config::snapshot_checkout_identity_strict(&repo_h1_s).unwrap();
        {
            let raw = rusqlite::Connection::open(&h1_path).unwrap();
            // Exact Cycle 42 schema: `rearm_after_rowid` exists, `delivery_generation` absent!
            raw.execute_batch(
                "CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at TEXT NOT NULL);
                 CREATE TABLE agent_messages (
                    id TEXT PRIMARY KEY, from_provider TEXT NOT NULL, to_provider TEXT NOT NULL,
                    project TEXT NOT NULL DEFAULT 'global', subject TEXT NOT NULL, body TEXT NOT NULL,
                    thread_id TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'note',
                    session_outcome TEXT, status TEXT NOT NULL DEFAULT 'unread', created_at TEXT NOT NULL,
                    checkout_canon_key TEXT, checkout_requires_git INTEGER,
                    checkout_state TEXT, created_at_ns INTEGER,
                    execution_verified INTEGER NOT NULL DEFAULT 0,
                    rearmed_at_ns INTEGER, rearm_after_rowid INTEGER
                 );
                 CREATE TABLE message_delivery_rearms (
                    msg_id TEXT NOT NULL, session_id TEXT NOT NULL, rearmed_at TEXT NOT NULL,
                    rearmed_at_ns INTEGER,
                    PRIMARY KEY (msg_id, session_id)
                 );",
            )
            .unwrap();
            raw.execute(
                "INSERT INTO schema_meta (key, value, updated_at) VALUES ('legacy_unclaimed_provenance', 'unverified_c40_c41_upgrade', ?1)",
                rusqlite::params![t_m],
            )
            .unwrap();
            // rowid=1: Cycle 41 tombstone, Cycle 42 left `rearm_after_rowid = NULL` and legitimately acked!
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_canon_key, checkout_requires_git, checkout_state, created_at_ns, rearmed_at_ns, rearm_after_rowid)
                 VALUES ('msg_c42_null_ack', 'claude', 'codex', ?1, 'Ack with NULL floor', 'b', 't1', 'coordination', 'ack', ?2, ?3, 0, 'resolved', ?4, ?5, NULL)",
                rusqlite::params![repo_h1_s, t_m, ck_h1, t_m_ns, t_rearm_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_canon_key, checkout_requires_git, checkout_state, created_at_ns)
                 VALUES ('msg_row2_h4701', 'claude', 'codex', ?1, 'Filler', 'b', 't2', 'note', 'read', ?2, ?3, 0, 'resolved', ?4)",
                rusqlite::params![repo_h1_s, t_rep, ck_h1, t_rep_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_delivery_rearms (msg_id, session_id, rearmed_at, rearmed_at_ns)
                 VALUES ('msg_c42_null_ack', 'ses_c41_prev', ?1, ?2)",
                rusqlite::params![t_rearm, t_rearm_ns],
            )
            .unwrap();
        }
        let db_h1 = Db::open(&h1_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&h1_path).unwrap();
            let (st, fl, gen_v, prov): (String, i64, i64, Option<String>) = raw
                .query_row(
                    "SELECT status, rearm_after_rowid, delivery_generation, rearm_provenance
                     FROM agent_messages WHERE id = 'msg_c42_null_ack'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(
                (st.as_str(), fl, gen_v, prov.as_deref()),
                ("ack", 2, 1, Some("staged_unverified")),
                "H47-01: NULL floor on post-C41 schema MUST preserve `ack`, install floor=2, and stamp staged_unverified!"
            );
            let amb: String = raw
                .query_row("SELECT value FROM schema_meta WHERE key = 'c47_ambiguous_legacy_rearms'", [], |r| r.get(0))
                .unwrap();
            assert!(amb.contains("msg_c42_null_ack"), "H47-01: Must record state-bound evidence! Got: {amb}");
        }
        db_h1.record_known_checkout(&repo_h1_s, Some("RepoH4701")).unwrap();
        run_watchdog_patrol_once(&db_h1, &cfg, &engine, &tx).await;
        assert_eq!(
            db_h1.list_spawned_sessions(10).unwrap().len(),
            0,
            "H47-01: Watchdog MUST NOT duplicate-dispatch NULL-floor Cycle 42 `ack`!"
        );

        // -----------------------------------------------------------------------
        // H47-03: Generic PATCH MUST reject arbitrary status strings AND reject reopening
        // rearmed/staged-ambiguous consumed missions via `status = "unread"`!
        // -----------------------------------------------------------------------
        assert!(
            matches!(
                db_h1
                    .mark_agent_message_status_authorized_gen("msg_c42_null_ack", "hacked_status", None, Some(1))
                    .unwrap(),
                crate::db::MarkMessageStatusOutcome::ProtectedDeliveryConflict(_)
            ),
            "H47-03: Invalid status string MUST be rejected!"
        );
        assert!(
            matches!(
                db_h1
                    .mark_agent_message_status_authorized_gen("msg_c42_null_ack", "unread", None, Some(1))
                    .unwrap(),
                crate::db::MarkMessageStatusOutcome::ProtectedDeliveryConflict(_)
            ),
            "H47-03: Generic PATCH `ack -> unread` on rearmed mission MUST be rejected (must use /rearm)!"
        );
        {
            let raw = rusqlite::Connection::open(&h1_path).unwrap();
            let (st, prov): (String, Option<String>) = raw
                .query_row(
                    "SELECT status, rearm_provenance FROM agent_messages WHERE id = 'msg_c42_null_ack'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!((st.as_str(), prov.as_deref()), ("ack", Some("staged_unverified")));
            let amb: String = raw
                .query_row("SELECT value FROM schema_meta WHERE key = 'c47_ambiguous_legacy_rearms'", [], |r| r.get(0))
                .unwrap();
            assert!(amb.contains("msg_c42_null_ack"), "H47-03: Rejected PATCH MUST NOT clear ambiguity evidence!");
        }

        // -----------------------------------------------------------------------
        // H47-02: Explicit Cycle 43/44 gen-1 rearms (`rearm_recon_ver = None`, `rearmed_generation = 1`)
        // AND already-repaired Cycle 45 ownerless unread rearms MUST preserve authentic floors so
        // legitimate post-rearm replies survive migration!
        // -----------------------------------------------------------------------
        for (tag, recon_ver_opt) in [("c44_explicit_gen1", None), ("c45_ownerless_repaired", Some("c45_authoritative"))] {
            let h2_path = base.join(format!("h4702_{tag}.db"));
            {
                let raw = rusqlite::Connection::open(&h2_path).unwrap();
                raw.execute_batch(
                    "CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at TEXT NOT NULL);
                     CREATE TABLE agent_messages (
                        id TEXT PRIMARY KEY, from_provider TEXT NOT NULL, to_provider TEXT NOT NULL,
                        project TEXT NOT NULL DEFAULT 'global', subject TEXT NOT NULL, body TEXT NOT NULL,
                        thread_id TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'note',
                        session_outcome TEXT, status TEXT NOT NULL DEFAULT 'unread', created_at TEXT NOT NULL,
                        checkout_canon_key TEXT, checkout_requires_git INTEGER,
                        checkout_state TEXT, created_at_ns INTEGER,
                        execution_verified INTEGER NOT NULL DEFAULT 0,
                        rearmed_at_ns INTEGER, rearm_after_rowid INTEGER,
                        delivery_generation INTEGER NOT NULL DEFAULT 0
                     );
                     CREATE TABLE message_delivery_rearms (
                        msg_id TEXT NOT NULL, session_id TEXT NOT NULL, rearmed_at TEXT NOT NULL,
                        rearmed_at_ns INTEGER, rearmed_generation INTEGER NOT NULL DEFAULT 0,
                        PRIMARY KEY (msg_id, session_id)
                     );",
                )
                .unwrap();
                raw.execute(
                    "INSERT INTO schema_meta (key, value, updated_at) VALUES ('legacy_unclaimed_provenance', 'unverified_c40_c41_upgrade', ?1)",
                    rusqlite::params![t_m],
                )
                .unwrap();
                if let Some(rv) = recon_ver_opt {
                    raw.execute(
                        "INSERT INTO schema_meta (key, value, updated_at) VALUES ('rearm_reconciliation_version', ?1, ?2)",
                        rusqlite::params![rv, t_rearm],
                    )
                    .unwrap();
                }
                // rowid=1: explicit gen-1 rearm with authentic floor = 1
                raw.execute(
                    "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_state, created_at_ns, rearmed_at_ns, rearm_after_rowid, delivery_generation)
                     VALUES ('msg_auth_g1', 'claude', 'codex', 'H4702Proj', 'Auth G1', 'b', 't1', 'coordination', 'unread', ?1, 'alias', ?2, ?3, 1, 1)",
                    rusqlite::params![t_m, t_m_ns, t_rearm_ns],
                )
                .unwrap();
                // rowid=2: LEGITIMATE post-rearm reply (`rowid 2 > floor 1`)!
                raw.execute(
                    "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_state, created_at_ns)
                     VALUES ('rep_legit_g1', 'codex', 'claude', 'H4702Proj', 'Done', 'b', 't2', 'note', 'unread', ?1, 'alias', ?2)",
                    rusqlite::params![t_rep, t_rep_ns],
                )
                .unwrap();
                // rowid=3: later unrelated message (`migration_max_msg_rowid = 3 > 2`)
                raw.execute(
                    "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, checkout_state, created_at_ns)
                     VALUES ('msg_later_row3', 'claude', 'codex', 'H4702Proj', 'Later', 'b', 't3', 'note', 'read', ?1, 'alias', ?2)",
                    rusqlite::params![t_rep, t_rep_ns],
                )
                .unwrap();
                raw.execute(
                    "INSERT INTO message_delivery_rearms (msg_id, session_id, rearmed_at, rearmed_at_ns, rearmed_generation)
                     VALUES ('msg_auth_g1', 'ses_prev_g1', ?1, ?2, 1)",
                    rusqlite::params![t_rearm, t_rearm_ns],
                )
                .unwrap();
            }
            let db_h2 = Db::open(&h2_path).unwrap();
            {
                let raw = rusqlite::Connection::open(&h2_path).unwrap();
                let (fl, prov): (i64, Option<String>) = raw
                    .query_row(
                        "SELECT rearm_after_rowid, rearm_provenance FROM agent_messages WHERE id = 'msg_auth_g1'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .unwrap();
                assert_eq!(
                    (fl, prov.as_deref()),
                    (1, Some("authoritative")),
                    "H47-02 ({tag}): Authentic floor=1 MUST NOT be overwritten to migration_max_msg_rowid=3!"
                );
            }
            assert_eq!(
                sweep_replied_peer_messages(&db_h2),
                1,
                "H47-02 ({tag}): Legitimate post-rearm reply (rowid=2 > floor=1) MUST survive migration!"
            );
        }

        // -----------------------------------------------------------------------
        // M47-04: Malformed & mixed-type session JSON metadata MUST preserve protected
        // reservations, reconstruct valid JSON, and record conflicts in `schema_meta`!
        // -----------------------------------------------------------------------
        let m4_path = base.join("m4704_malformed_session_json.db");
        let db_m4_init = Db::open(&m4_path).unwrap();
        drop(db_m4_init);
        {
            let raw = rusqlite::Connection::open(&m4_path).unwrap();
            // Case A: completely invalid `delivered_msg_ids = "{bad_json"`
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, delivery_generation)
                 VALUES ('msg_mal_ids', 'claude', 'codex', 'M4704Proj', 'Mal IDs', 'b', 't1', 'coordination', 'unread', ?1, ?2, 0)",
                rusqlite::params![t_m, t_m_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, external_session_id, created_at, started_at, finished_at, delivered_msg_ids, delivered_msg_generations, delivery_trusted, execution_started)
                 VALUES ('ses_mal_ids', 'codex', 'claude', '/tmp/m4', 'M4704Proj', 'MI', 'p', 'antigravity_queue', 'failed', 'conv_mi', ?1, ?1, ?1, '{bad_json', '{\"msg_mal_ids\":0}', 1, 1)",
                rusqlite::params![t_rep],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_deliveries (msg_id, session_id, status, updated_at, delivery_generation)
                 VALUES ('msg_mal_ids', 'ses_mal_ids', 'failed_after_handoff', ?1, 0)",
                rusqlite::params![t_rep],
            )
            .unwrap();
            // Case B: mixed-type `delivered_msg_ids = "[123, null, \"msg_mal_mix\"]"` + invalid `delivered_msg_generations`
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, delivery_generation)
                 VALUES ('msg_mal_mix', 'claude', 'codex', 'M4704Proj', 'Mal Mix', 'b', 't2', 'coordination', 'unread', ?1, ?2, 0)",
                rusqlite::params![t_m, t_m_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, external_session_id, created_at, started_at, finished_at, delivered_msg_ids, delivered_msg_generations, delivery_trusted, execution_started)
                 VALUES ('ses_mal_mix', 'codex', 'claude', '/tmp/m4', 'M4704Proj', 'MM', 'p', 'antigravity_queue', 'failed', 'conv_mm', ?1, ?1, ?1, '[123, null, \"msg_mal_mix\"]', '{\"msg_mal_mix\":\"bad_type\"}', 1, 1)",
                rusqlite::params![t_rep],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_deliveries (msg_id, session_id, status, updated_at, delivery_generation)
                 VALUES ('msg_mal_mix', 'ses_mal_mix', 'failed_after_handoff', ?1, 0)",
                rusqlite::params![t_rep],
            )
            .unwrap();
        }
        let db_m4 = Db::open(&m4_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&m4_path).unwrap();
            for (mid, sid) in [("msg_mal_ids", "ses_mal_ids"), ("msg_mal_mix", "ses_mal_mix")] {
                let md_row: Option<(String, String, i64)> = raw
                    .query_row(
                        "SELECT session_id, status, delivery_generation FROM message_deliveries WHERE msg_id = ?1",
                        rusqlite::params![mid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .unwrap();
                assert_eq!(
                    md_row,
                    Some((sid.into(), "failed_after_handoff".into(), 0)),
                    "M47-04: Protected reservation for {mid} MUST survive malformed session JSON!"
                );
                let (ids_s, gens_s): (String, String) = raw
                    .query_row(
                        "SELECT delivered_msg_ids, delivered_msg_generations FROM spawned_sessions WHERE id = ?1",
                        rusqlite::params![sid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .unwrap();
                assert_eq!(ids_s, format!("[\"{mid}\"]"), "M47-04: Reconstructed IDs for {sid}!");
                assert_eq!(gens_s, format!("{{\"{mid}\":0}}"), "M47-04: Reconstructed gens for {sid}!");
            }
            let q_conf: String = raw
                .query_row("SELECT value FROM schema_meta WHERE key = 'c46_quarantined_metadata_conflicts'", [], |r| r.get(0))
                .unwrap();
            assert!(
                q_conf.contains("msg_mal_ids") && q_conf.contains("msg_mal_mix"),
                "M47-04: Malformed session metadata MUST be quarantined in schema_meta! Got: {q_conf}"
            );
        }

        // -----------------------------------------------------------------------
        // M47-05: Protected `/rearm` spanning TWO consecutive failures MUST reject
        // duplicated generationless retries once `delivery_generation > 0`!
        // -----------------------------------------------------------------------
        let m5_path = base.join("m4705_two_failures_rearm.db");
        let db_m5 = Db::open(&m5_path).unwrap();
        {
            let raw = rusqlite::Connection::open(&m5_path).unwrap();
            raw.execute(
                "INSERT INTO agent_messages (id, from_provider, to_provider, project, subject, body, thread_id, kind, status, created_at, created_at_ns, delivery_generation)
                 VALUES ('msg_m5', 'claude', 'codex', 'M4705Proj', 'Two failures', 'b', 't1', 'coordination', 'unread', ?1, ?2, 0)",
                rusqlite::params![t_m, t_m_ns],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, external_session_id, created_at, started_at, finished_at, delivered_msg_ids, delivered_msg_generations, delivery_trusted, execution_started)
                 VALUES ('ses_fail_1', 'codex', 'claude', '/tmp/m5', 'M4705Proj', 'F1', 'p', 'antigravity_queue', 'failed', 'conv_f1', ?1, ?1, ?1, '[\"msg_m5\"]', '{\"msg_m5\":0}', 1, 1)",
                rusqlite::params![t_rearm],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_deliveries (msg_id, session_id, status, updated_at, delivery_generation)
                 VALUES ('msg_m5', 'ses_fail_1', 'failed_after_handoff', ?1, 0)",
                rusqlite::params![t_rearm],
            )
            .unwrap();
        }
        // Failure #1 (gen=0): generationless `/rearm` succeeds -> advances to gen=1
        assert!(
            rearm_message_delivery_and_clear_watchdog_with_expected(&db_m5, &tx, "msg_m5", None).unwrap(),
            "M47-05: Initial gen-0 protected `/rearm` without expected_generation retains backward compat!"
        );
        // Replacement delivery (gen=1) also fails after handoff!
        {
            let raw = rusqlite::Connection::open(&m5_path).unwrap();
            raw.execute(
                "INSERT INTO spawned_sessions (id, target_provider, requested_by, repo_path, project, title, prompt, mode, status, external_session_id, created_at, started_at, finished_at, delivered_msg_ids, delivered_msg_generations, delivery_trusted, execution_started)
                 VALUES ('ses_fail_2', 'codex', 'claude', '/tmp/m5', 'M4705Proj', 'F2', 'p', 'antigravity_queue', 'failed', 'conv_f2', ?1, ?1, ?1, '[\"msg_m5\"]', '{\"msg_m5\":1}', 1, 1)",
                rusqlite::params![t_rep],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO message_deliveries (msg_id, session_id, status, updated_at, delivery_generation)
                 VALUES ('msg_m5', 'ses_fail_2', 'failed_after_handoff', ?1, 1)",
                rusqlite::params![t_rep],
            )
            .unwrap();
        }
        // Duplicated generationless retry (`None`) AND stale `Some(0)` MUST be rejected!
        assert!(
            !rearm_message_delivery_and_clear_watchdog_with_expected(&db_m5, &tx, "msg_m5", None).unwrap(),
            "M47-05: Delayed generationless `/rearm` MUST be rejected when delivery_generation > 0!"
        );
        assert!(
            !rearm_message_delivery_and_clear_watchdog_with_expected(&db_m5, &tx, "msg_m5", Some(0)).unwrap(),
            "M47-05: Stale expected_generation=0 MUST be rejected on gen-1 failure!"
        );
        // Explicit matching `Some(1)` succeeds cleanly -> advances to gen=2!
        assert!(
            rearm_message_delivery_and_clear_watchdog_with_expected(&db_m5, &tx, "msg_m5", Some(1)).unwrap(),
            "M47-05: Matching expected_generation=1 MUST succeed!"
        );
        {
            let raw = rusqlite::Connection::open(&m5_path).unwrap();
            let gen_final: i64 = raw
                .query_row("SELECT delivery_generation FROM agent_messages WHERE id = 'msg_m5'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(gen_final, 2);
        }

        drop(db_h1);
        drop(db_m4);
        drop(db_m5);
        let _ = std::fs::remove_dir_all(&base);
    }
}
