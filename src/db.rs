use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
    db_path: Arc<std::path::PathBuf>,
}

static IN_PROCESS_WO_LEASES: std::sync::OnceLock<Mutex<std::collections::HashSet<std::path::PathBuf>>> =
    std::sync::OnceLock::new();

fn in_process_wo_leases() -> &'static Mutex<std::collections::HashSet<std::path::PathBuf>> {
    IN_PROCESS_WO_LEASES.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

/// Codex R31 P1 #2 + P2 #8: Cross-process, OS-kernel crash-safe non-blocking exclusive lease per
/// `(db_path, work_order_id)`. Combines an in-process canonical-path lock set with a non-blocking
/// OS file lock (`LockFileEx` on Windows / `flock` on Unix) so neither startup reaping, daemon
/// orphan polling, escalation, nor concurrent Apply can stomp on a live standalone MCP/CLI worker
/// or active Apply, and any crashed process releases its lease instantly via the OS kernel!
pub struct WorkOrderExecutionLease {
    lock_path: std::path::PathBuf,
    file: Option<std::fs::File>,
}

impl WorkOrderExecutionLease {
    /// Codex R31 P1 #2 + R32 P1 #4 + R33 P1 #4: Non-blocking cross-process + in-process exclusive
    /// OS lease at an explicit canonical lock file path (used both for DB-scoped work-order leases
    /// AND checkout-scoped `<git-dir>/equinox-apply.lock` independent of `EQUINOX_HOME`!).
    pub fn try_acquire_at_path(lock_path: std::path::PathBuf) -> Result<Option<Self>> {
        let lock_path = match lock_path.parent() {
            Some(parent) => {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("Failed creating lease dir {}", parent.display())
                })?;
                let canon_parent =
                    std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
                match lock_path.file_name() {
                    Some(name) => canon_parent.join(name),
                    None => lock_path,
                }
            }
            None => lock_path,
        };
        {
            let mut set = in_process_wo_leases()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !set.insert(lock_path.clone()) {
                return Ok(None);
            }
        }
        struct InProcGuard {
            path: std::path::PathBuf,
            disarmed: bool,
        }
        impl Drop for InProcGuard {
            fn drop(&mut self) {
                if !self.disarmed {
                    let mut set = in_process_wo_leases()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    set.remove(&self.path);
                }
            }
        }
        let mut in_proc = InProcGuard {
            path: lock_path.clone(),
            disarmed: false,
        };
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // Codex R34 P1 #4: Open with exclusive sharing (`share_mode(0)`) so the kernel lock
            // binds to the open kernel file object (not only the parent's LockFileEx table),
            // allowing an explicitly duplicated child handle (`Stdio::from`) to keep the checkout
            // lease held across parent crash until the mutating child & descendants exit!
            opts.share_mode(0);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = match opts.open(&lock_path) {
            Ok(f) => f,
            Err(err) => {
                #[cfg(windows)]
                if err.raw_os_error() == Some(32) || err.raw_os_error() == Some(33) {
                    return Ok(None);
                }
                return Err(anyhow::anyhow!(
                    "Failed opening lease {}: {err}",
                    lock_path.display()
                ));
            }
        };

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::WouldBlock {
                    return Ok(None);
                }
                return Err(anyhow::anyhow!(
                    "flock(LOCK_EX|LOCK_NB) failed on {}: {err}",
                    lock_path.display()
                ));
            }
        }

        in_proc.disarmed = true;
        Ok(Some(Self {
            lock_path,
            file: Some(file),
        }))
    }

    /// Codex R34 P1 #4: Duplicate the underlying Windows exclusive-share (`share_mode(0)`) handle
    /// so a mutating child (`git apply`) can inherit it as `Stdio::from(...)`, keeping the OS
    /// kernel checkout lock held even if the parent Equinox process crashes mid-apply!
    #[cfg(windows)]
    pub fn try_clone_handle_for_child(&self) -> Result<std::fs::File> {
        self.file
            .as_ref()
            .ok_or_else(|| anyhow!("Execution lease file already released"))?
            .try_clone()
            .context("Failed duplicating Windows lease handle for child process")
    }

    /// Codex R34 P1 #4: Borrow the underlying Unix `flock(LOCK_EX)` fd so a `pre_exec` hook can
    /// `dup()` it without `FD_CLOEXEC` into the mutating child (`git apply`), preventing the
    /// kernel from releasing `flock` until both parent and child have exited!
    #[cfg(unix)]
    pub fn raw_fd(&self) -> Option<std::os::unix::io::RawFd> {
        use std::os::unix::io::AsRawFd;
        self.file.as_ref().map(|f| f.as_raw_fd())
    }
}

impl Drop for WorkOrderExecutionLease {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            // Codex R34 P1 #4: On Unix, intentionally close the fd WITHOUT calling `flock(LOCK_UN)`
            // so any inherited child fd referencing the same open file description keeps `LOCK_EX`
            // held until the child exits; when no child holds it, closing releases `flock` immediately!
            // On Windows, `share_mode(0)` releases automatically when the last handle (parent + child) closes.
            drop(file);
        }
        let mut set = in_process_wo_leases()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        set.remove(&self.lock_path);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryItem {
    pub id: String,
    pub kind: String,
    pub scope: String,
    #[serde(default)]
    pub repo_key: String,
    pub title: String,
    pub content: String,
    pub source_provider: String,
    pub tags: Vec<String>,
    pub pinned: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewMemory {
    pub kind: String,
    pub scope: String,
    pub title: String,
    pub content: String,
    pub source_provider: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub pinned: bool,
}

/// Single authoritative realized-savings rule across ALL Equinox views, ledgers, MCP tools, and APIs:
/// ONLY POSITIVELY VERIFIED (`verify_passed == Some(true)`) work orders with `status IN ('succeeded', 'applied')` earn realized savings!
pub fn realized_work_order_tokens_saved(
    status: &str,
    verify_passed: Option<bool>,
    raw_tokens: i64,
) -> i64 {
    if (status == "succeeded" || status == "applied") && verify_passed == Some(true) {
        raw_tokens.max(0)
    } else {
        0
    }
}

/// M17-05: Typed failure category assigned at the originating failure site so infrastructure,
/// verification-queue exhaustion, RAM/VRAM envelope, and scope-gate rejections NEVER rely on
/// fragile prose matching or unfairly penalize AIMD model quality scores.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkOrderFailureCategory {
    ScopeGate,
    Infrastructure,
    ModelQuality,
}

impl WorkOrderFailureCategory {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ScopeGate => "scope_gate",
            Self::Infrastructure => "infrastructure",
            Self::ModelQuality => "model_quality",
        }
    }

    pub fn from_db_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "scope_gate" => Some(Self::ScopeGate),
            "infrastructure" => Some(Self::Infrastructure),
            "model_quality" => Some(Self::ModelQuality),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkOrder {
    pub id: String,
    pub title: String,
    pub spec: String,
    pub repo_path: String,
    pub files_hint: Vec<String>,
    pub verify_cmd: Option<String>,
    pub use_worktree: bool,
    pub worktree_path: Option<String>,
    pub branch_name: Option<String>,
    pub requested_by: String,
    pub assigned_engine: String,
    pub escalate_to: Option<String>,
    pub status: String,
    pub max_steps: i64,
    pub steps_taken: i64,
    pub local_tokens_in: i64,
    pub local_tokens_out: i64,
    pub frontier_tokens_saved: i64,
    pub verify_passed: Option<bool>,
    pub verify_output: Option<String>,
    pub git_diff: Option<String>,
    pub summary: Option<String>,
    pub error: Option<String>,
    #[serde(default)]
    pub local_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_model_label: Option<String>,
    #[serde(default)]
    pub task_category: String,
    #[serde(default)]
    pub duration_ms: i64,
    #[serde(default)]
    pub diff_lines_added: i64,
    #[serde(default)]
    pub diff_lines_removed: i64,
    #[serde(default)]
    pub tool_errors: i64,
    #[serde(default)]
    pub quality_score: i64,
    #[serde(default)]
    pub audit_report: Option<String>,
    /// SHA-256 hex digest of the full untruncated git diff at the exact moment verification passed (TOCTOU apply guard).
    #[serde(default)]
    pub verified_patch_sha256: Option<String>,
    /// M17-05: Typed originating failure category (persisted so AIMD & backfill never rely on error prose alone).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_category: Option<WorkOrderFailureCategory>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InsightReportRow {
    pub id: String,
    pub window_days: i64,
    pub generated_by_model: String,
    pub trigger_source: String, // "idle_auto" | "manual"
    pub headline: String,
    pub payload_json: String,
    pub html_path: Option<String>,
    pub created_at: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionFacetCacheRow {
    pub provider: String,
    pub session_id: String,
    pub mtime_secs: i64,
    pub payload_json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SsotRule {
    pub id: String,
    pub title: String,
    pub content: String,
    pub scope: String, // "global" or repo name
    pub enabled: bool,
    pub source: String, // "user" | "insights"
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpGatewayServer {
    pub id: String,
    pub name: String,
    pub source_provider: String, // "claude" | "codex" | "gemini" | "manual"
    pub transport: String,       // "stdio" | "http"
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env_json: String,
    pub url: Option<String>,
    pub headers_json: String,
    pub enabled: bool,
    pub absorbed: bool,
    pub tool_count: i64,
    pub est_tokens_saved: i64,
    pub last_indexed_at: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpGatewayTool {
    pub server_id: String,
    pub server_name: String,
    pub tool_name: String,
    pub description: String,
    pub input_schema_json: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KaizenExperiment {
    pub id: String,
    pub title: String,
    pub kind: String, // "rule_ssot" | "mcp_diet" | "cli_filter" | "model_switch" | "workflow"
    pub hypothesis: String,
    pub action_payload_json: String,
    pub linked_rule_id: Option<String>,
    pub status: String, // "active" | "validated" | "regressed" | "reverted"
    pub baseline_avg_tokens: i64,
    pub baseline_quality: f64,
    pub baseline_friction: f64,
    pub current_avg_tokens: i64,
    pub current_quality: f64,
    pub current_friction: f64,
    pub delta_tokens_pct: f64,
    pub delta_quality: f64,
    pub verdict_note: String,
    pub started_at: String,
    pub evaluated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoResearchRunRow {
    pub id: String,
    pub trigger_source: String,
    pub models_tested_json: String,
    pub tasks_count: i64,
    pub winner_model: String,
    pub results_json: String,
    pub summary_pt: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentFileLease {
    pub id: String,
    pub repo_path: String,
    pub file_pattern: String,
    /// M20-04: True when created from structured verbatim filenames (`literal_files`);
    /// literal leases never expand `*`/`?` wildcards during overlap checks!
    #[serde(default)]
    pub is_literal: bool,
    pub holder_provider: String,
    pub holder_session: String,
    pub reason: String,
    pub expires_at: String,
    pub created_at: String,
}

/// N27-01 + M26-02: Strongly-typed structured message kind preventing arbitrary string
/// drift across DB inserts, MCP callers, and collision-coordination predicates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentMessageKind {
    #[default]
    Note,
    Coordination,
    Handoff,
}

impl AgentMessageKind {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "coordination" => Self::Coordination,
            "handoff" => Self::Handoff,
            _ => Self::Note,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Note => "note",
            Self::Coordination => "coordination",
            Self::Handoff => "handoff",
        }
    }

    pub fn is_coordination(self) -> bool {
        matches!(self, Self::Coordination | Self::Handoff)
    }
}

impl Serialize for AgentMessageKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for AgentMessageKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(Self::parse(&s))
    }
}

/// M34-01: Explicit structured session outcome carried by peer replies so progress/blocked
/// updates NEVER prematurely complete or release an active `antigravity_queue` reservation!
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentMessageOutcome {
    Progress,
    Blocked,
    Succeeded,
    Failed,
}

impl AgentMessageOutcome {
    /// L35-01: Strict 1-to-1 contract with the MCP schema (`progress | blocked | succeeded | failed`).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "progress" => Some(Self::Progress),
            "blocked" => Some(Self::Blocked),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Progress => "progress",
            Self::Blocked => "blocked",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
        }
    }
}

impl Serialize for AgentMessageOutcome {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for AgentMessageOutcome {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "Invalid session_outcome `{s}` (expected progress|blocked|succeeded|failed)"
            ))
        })
    }
}

/// M34-04 + M39-01 + CL-L39-01: Single authoritative canonical peer-provider alias table shared
/// by BOTH Rust normalization (`canonical_peer_provider`) AND indexed SQLite sweep expansion
/// (`peer_provider_sql_aliases`) — zero drift possible!
pub const CANONICAL_PEER_PROVIDER_ALIASES: &[(&str, &[&str])] = &[
    ("claude", &["claude", "claude-code", "claude_code"]),
    ("codex", &["codex", "openai"]),
    ("gemini", &["gemini", "antigravity", "agy"]),
    ("dashboard", &["dashboard"]),
    ("local", &["local", "local_gpu"]),
];

pub fn canonical_peer_provider(p: &str) -> Option<&'static str> {
    let clean = p.trim().to_ascii_lowercase();
    for &(canon, aliases) in CANONICAL_PEER_PROVIDER_ALIASES {
        if aliases.iter().any(|&a| a == clean) {
            return Some(canon);
        }
    }
    None
}

pub fn peer_provider_sql_aliases(canon: &str) -> &'static [&'static str] {
    for &(c, aliases) in CANONICAL_PEER_PROVIDER_ALIASES {
        if c == canon {
            return aliases;
        }
    }
    &[]
}

/// M39-07: Strict RFC3339 -> UTC epoch nanoseconds parser shared across SQLite persistence,
/// queue ordering, claim expiration checks, and watchdog batch sorting (rejects non-RFC3339
/// date-only strings like `"2099-01-01"` AND preserves exact sub-millisecond mixed-offset order!).
pub fn parse_rfc3339_utc_nanos(raw: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .and_then(|dt| dt.with_timezone(&Utc).timestamp_nanos_opt())
}

/// M36-05 + M37-07: Shared canonical project key for peer reply acknowledgement across BOTH
/// immediate reply ack AND background sweep — separates exact filesystem checkouts (`path:...`)
/// from human project names (`name:...`) while preserving verbatim POSIX path whitespace!
pub fn canonical_reply_project_key(raw: &str) -> Option<String> {
    if raw.trim().is_empty() {
        return None;
    }
    if raw.contains('/') || raw.contains('\\') {
        let ck = crate::config::canonical_repo_key(raw);
        if ck.is_empty() {
            None
        } else {
            Some(format!("path:{ck}"))
        }
    } else {
        Some(format!("name:{}", raw.trim().to_ascii_lowercase()))
    }
}

/// M36-05 + M37-05: Shared canonical provider-direction, broadcast, and strict chronological
/// predicate used by BOTH immediate reply ack AND background sweep:
/// - Enforces exact canonical peer allowlist & rejects canonical self-replies (`openai -> codex`)
/// - Fails CLOSED (`false`) if `require_timestamps` is true and either timestamp fails RFC3339 parse
/// - Resolves equal timestamps deterministically (`msg_id < reply_id`) so opposing equal-timestamp
///   messages can NEVER mutually acknowledge each other!
#[allow(clippy::too_many_arguments)]
pub fn peer_reply_matches_message(
    replier: &str,
    recipient: &str,
    msg_from: &str,
    msg_to: &str,
    reply_dt_opt: Option<chrono::DateTime<Utc>>,
    msg_dt_opt: Option<chrono::DateTime<Utc>>,
    require_timestamps: bool,
    reply_id_opt: Option<&str>,
    msg_id_opt: Option<&str>,
) -> bool {
    let Some(r_from) = canonical_peer_provider(replier) else {
        return false;
    };
    let Some(r_to) = canonical_peer_provider(recipient) else {
        return false;
    };
    if !matches!(r_from, "claude" | "codex" | "gemini" | "dashboard")
        || !matches!(r_to, "claude" | "codex" | "gemini" | "dashboard")
        || r_from == r_to
    {
        return false;
    }
    let from_ok = canonical_peer_provider(msg_from) == Some(r_to);
    let to_ok = canonical_peer_provider(msg_to) == Some(r_from)
        || msg_to.trim().eq_ignore_ascii_case("all");
    if !(from_ok && to_ok) {
        return false;
    }
    if require_timestamps {
        let (Some(r_dt), Some(m_dt)) = (reply_dt_opt, msg_dt_opt) else {
            return false;
        };
        if m_dt < r_dt {
            true
        } else if m_dt == r_dt {
            match (msg_id_opt, reply_id_opt) {
                (Some(mid), Some(rid)) => mid < rid,
                _ => false,
            }
        } else {
            false
        }
    } else if let (Some(r_dt), Some(m_dt)) = (reply_dt_opt, msg_dt_opt) {
        if m_dt < r_dt {
            true
        } else if m_dt == r_dt {
            match (msg_id_opt, reply_id_opt) {
                (Some(mid), Some(rid)) => mid < rid,
                _ => false,
            }
        } else {
            false
        }
    } else {
        true
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentMessage {
    pub id: String,
    pub from_provider: String,
    pub to_provider: String,
    pub project: String,
    pub subject: String,
    pub body: String,
    pub thread_id: String,
    /// M26-01 + M26-02 + N27-01: Explicit structured message kind (`note` | `coordination` | `handoff`).
    /// Only `Coordination` and `Handoff` represent intentional cross-AI coordination;
    /// ordinary `Note` messages never suppress concurrent-edit collision alerts.
    #[serde(default)]
    pub kind: AgentMessageKind,
    /// M34-01: Optional structured session outcome (`progress` | `blocked` | `succeeded` | `failed`).
    /// Only explicit terminal outcomes (`succeeded` | `failed`) complete active relay sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_outcome: Option<AgentMessageOutcome>,
    pub status: String, // "unread" | "read" | "ack"
    pub created_at: String,
}

/// M34-02 + M34-03 + M36-03: Returned by `expire_stale_spawned_session_atomic` when a live session
/// actually expired inside SQLite, carrying its persisted enqueue-time `checkout_canon_key` and
/// any revoked uncollected `delivered_msg_ids` for exact retry recovery.
#[derive(Debug, Clone)]
pub struct ExpiredSpawnedSession {
    pub id: String,
    pub mode: String,
    pub prior_status: String,
    pub target_provider: String,
    pub checkout_canon_key: String,
    pub revoked_msg_ids: Vec<String>,
}

/// H36-01 + H37-01 + M36-07: Durable record of observed checkout directories distinguishing
/// historically independent Git checkout roots (`had_own_git_root == true`) from ordinary working
/// subdirectories AND retaining ALL historical display aliases (`known_checkout_aliases`)!
#[derive(Debug, Clone)]
pub struct KnownCheckoutRecord {
    pub raw_norm: String,
    pub repo_path: String,
    pub display_name: Option<String>,
    pub had_own_git_root: bool,
    pub checkout_canon_key: String,
    pub aliases: Vec<String>,
}

/// H38-01 + H38-03 + H39-03 + H41-03: Unread peer message projected WITH its persisted ingestion-time
/// checkout identity, explicit `checkout_state` (`resolved` | `unresolved_invalid` | `alias` |
/// legacy `None`), and optional `rearmed_at_ns` recovery timestamp, excluding messages already
/// tracked in durable `message_deliveries`!
#[derive(Debug, Clone)]
pub struct WatchdogCandidateMessage {
    pub msg: AgentMessage,
    pub checkout_canon_key: Option<String>,
    pub checkout_requires_git: Option<bool>,
    pub checkout_state: Option<String>,
    pub rearmed_at_ns: Option<i64>,
}

/// M38-08 + H38-04 + H39-03 + H39-04 + M39-02 + H41-03 + CL-L38-01: Lightweight body-free metadata
/// projection for indexed sargable background sweep (zero `body` payload read, carrying SQLite
/// `rowid`, persisted checkout identity, explicit `checkout_state`, normalized `created_at_ns`,
/// recovery watermark (`rearmed_at_ns`, `rearm_after_rowid`), and verified execution provenance!).
#[derive(Debug, Clone)]
pub struct SweepMessageMeta {
    pub rowid: i64,
    pub id: String,
    pub from_provider: String,
    pub to_provider: String,
    pub project: String,
    pub subject: String,
    pub thread_id: String,
    pub session_outcome: Option<AgentMessageOutcome>,
    pub created_at: String,
    pub created_at_ns: Option<i64>,
    pub checkout_canon_key: Option<String>,
    pub checkout_requires_git: Option<bool>,
    pub checkout_state: Option<String>,
    pub execution_verified: bool,
    pub rearm_after_rowid: Option<i64>,
}

/// H38-02: Collector-only dispatch payload returned EXCLUSIVELY by atomic claim collection
/// (`GET /api/orchestrator/dispatch-queue`), keeping public `SpawnedSession` representations
/// completely credential-free across all status/diagnostic endpoints!
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimedDispatch {
    #[serde(flatten)]
    pub session: SpawnedSession,
    pub claim_token: String,
}

/// M36-01 + M36-02 + M36-03 + H37-03 + H38-02: Atomic collection-time claim & validation result
/// for queued Relay dispatches.
#[derive(Debug, Clone)]
pub enum QueuedDispatchCheckResult {
    Valid(ClaimedDispatch),
    NoLongerQueued,
    AlreadyClaimed,
    Invalidated {
        session: SpawnedSession,
        checkout_canon_key: String,
        revoked_msg_ids: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionAckScope {
    DeliveredIds(Vec<String>),
    SuppressFallback,
    ProjectFallback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionTransitionActor {
    /// External HTTP relay client (`POST /api/orchestrator/sessions/{id}/ack`).
    /// Restricted strictly to externally managed `antigravity_queue` sessions (M33-02).
    ExternalRelay,
    /// Owning internal daemon execution paths (CLI autonomous, local worker, watchdog timeout, verified reply).
    InternalDaemon,
}

/// CL-L33-02 + M33-02 + H37-02 + H37-03: Typed session lifecycle error for unambiguous HTTP mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionTransitionError {
    NotFound(String),
    InvalidStatus(String),
    IllegalTransition { id: String, from: String, to: String },
    ExternallyUnmanaged { id: String, mode: String },
    ClaimConflict { id: String, detail: String },
    ExternalSessionConflict { id: String, existing: String, attempted: String },
    CheckoutInvalidated { id: String, repo_path: String },
    Database(String),
}

impl std::fmt::Display for SessionTransitionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "Sessão `{id}` não encontrada."),
            Self::InvalidStatus(s) => write!(f, "Status de sessão inválido: `{s}`."),
            Self::IllegalTransition { id, from, to } => {
                write!(f, "Transição de estado ilegal para sessão `{id}`: `{from}` -> `{to}`.")
            }
            Self::ExternallyUnmanaged { id, mode } => write!(
                f,
                "Sessão `{id}` (`{mode}`) é gerenciada internamente pelo daemon Equinox e não aceita ACK externo."
            ),
            Self::ClaimConflict { id, detail } => {
                write!(f, "Conflito de posse/claim na sessão `{id}`: {detail}")
            }
            Self::ExternalSessionConflict { id, existing, attempted } => write!(
                f,
                "Sessão `{id}` já possui conversa externa `{existing}` e recusa substituição por `{attempted}`."
            ),
            Self::CheckoutInvalidated { id, repo_path } => write!(
                f,
                "Checkout `{repo_path}` da sessão `{id}` foi invalidado ou perdeu integridade Git."
            ),
            Self::Database(msg) => write!(f, "Erro de banco de dados na transição de sessão: {msg}"),
        }
    }
}

impl std::error::Error for SessionTransitionError {}

impl From<rusqlite::Error> for SessionTransitionError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Database(e.to_string())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnedSession {
    pub id: String,
    pub target_provider: String, // "claude" | "codex" | "gemini" | "local"
    pub requested_by: String,    // "dashboard" | "codex" | "claude" | "gemini" | "watchdog"
    pub model: Option<String>,
    pub repo_path: String,
    pub project: String,
    pub title: String,
    pub prompt: String,
    pub mode: String,            // "cli_autonomous" | "antigravity_queue" | "local_worker"
    pub status: String,          // "queued" | "running" | "dispatched_to_app" | "succeeded" | "failed"
    pub external_session_id: Option<String>,
    pub output_summary: Option<String>,
    pub error: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    #[serde(default)]
    pub delivered_msg_ids: Vec<String>,
    /// M32-02: Trusted provenance flag — `true` ONLY for sessions created by Equinox's trusted
    /// internal watchdog delivery path (pre-Cycle 33 / legacy HTTP rows default to `false`!).
    #[serde(default)]
    pub delivery_trusted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mission {
    pub id: String,
    pub title: String,
    pub objective: String,
    pub repo_path: String,
    pub status: String, // "active" | "done" | "paused"
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionNode {
    pub id: String,
    pub mission_id: String,
    pub title: String,
    pub spec: String,
    pub files_hint: Vec<String>,
    pub verify_cmd: Option<String>,
    pub assigned_engine: String, // "local" | "codex" | "gemini" | "claude" | "script"
    pub depends_on: Vec<String>,
    pub status: String, // "blocked" | "ready" | "running" | "done" | "failed"
    pub work_order_id: Option<String>,
    pub output_summary: Option<String>,
    pub position_idx: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkOrderStep {
    pub id: i64,
    pub work_order_id: String,
    pub step_no: i64,
    pub actor: String,
    pub tool_name: Option<String>,
    pub input_summary: String,
    pub output_summary: String,
    pub duration_ms: i64,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledTask {
    pub id: String,
    pub name: String,
    pub description: String,
    pub source: String,
    pub source_path: Option<String>,
    pub tier: String,
    pub provider: String,
    pub escalate_provider: Option<String>,
    pub schedule: String,
    pub rrule_raw: Option<String>,
    pub enabled: bool,
    pub notify_policy: String,
    pub command: Option<String>,
    pub prompt: Option<String>,
    pub repo_path: Option<String>,
    pub last_run_at: Option<String>,
    pub last_status: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRun {
    pub id: String,
    pub task_id: String,
    pub tier_used: String,
    pub provider_used: String,
    pub status: String,
    pub escalated: bool,
    pub silent: bool,
    pub output: String,
    pub local_tokens: i64,
    pub frontier_tokens_saved: i64,
    pub duration_ms: i64,
    pub started_at: String,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransitEvent {
    pub id: i64,
    pub kind: String,
    pub provider: String,
    pub title: String,
    pub detail: String,
    pub tokens_local: i64,
    pub tokens_saved: i64,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: i64,
    pub role: String, // "user" | "assistant"
    pub mode_requested: String,
    pub provider_used: String,
    pub route_reason: String,
    pub content: String,
    pub local_tokens: i64,
    pub frontier_tokens_saved: i64,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeridianStats {
    pub total_work_orders: i64,
    pub local_succeeded: i64,
    pub escalated_count: i64,
    pub total_task_runs: i64,
    pub t0_t1_runs: i64,
    pub t2_t3_runs: i64,
    pub local_tokens_used: i64,
    pub frontier_tokens_saved: i64,
    pub memory_count: i64,
    pub active_tasks: i64,
    pub local_offload_ratio: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RuntimeDiagnosticsSummary {
    pub work_orders_total_24h: u64,
    pub work_orders_succeeded_24h: u64,
    pub work_orders_applied_24h: u64,
    pub work_orders_failed_24h: u64,
    pub work_order_sla_timeouts_24h: u64,
    pub ram_guard_blocks_24h: u64,
    pub wddm_vram_guard_blocks_24h: u64,
    pub magnitude_evictions_24h: u64,
    pub orphaned_work_orders_24h: u64,
    pub scheduler_runs_ok_24h: u64,
    pub scheduler_runs_failed_24h: u64,
    pub scheduler_runs_skipped_24h: u64,
    pub engine_lifecycle_events_24h: u64,
    pub error_code_histogram: std::collections::BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderSavingsRow {
    pub provider: String,
    pub work_orders_offloaded: i64,
    pub mcp_context_calls: i64,
    pub local_tokens_used: i64,
    pub tokens_saved: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionHandoff {
    pub id: String,
    pub source_provider: String,
    pub source_session_id: Option<String>,
    pub target_provider: String,
    pub project: String,
    pub repo_path: String,
    pub worktree_path: Option<String>,
    pub git_branch: Option<String>,
    pub git_head: Option<String>,
    pub title: String,
    pub objective: String,
    pub completed_summary: String,
    pub pending_next_steps: String,
    pub touched_files: Vec<String>,
    pub git_diff_stat: Option<String>,
    pub resume_prompt: String,
    pub status: String, // "ready" | "claimed" | "completed"
    pub claimed_by: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewSessionHandoff {
    pub source_provider: String,
    pub source_session_id: Option<String>,
    pub target_provider: String,
    pub project: String,
    pub repo_path: String,
    pub worktree_path: Option<String>,
    pub git_branch: Option<String>,
    pub git_head: Option<String>,
    pub title: String,
    pub objective: String,
    pub completed_summary: String,
    pub pending_next_steps: String,
    pub touched_files: Vec<String>,
    pub git_diff_stat: Option<String>,
    pub resume_prompt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionTemplateStep {
    pub title: String,
    pub role: String,
    pub spec_template: String,
    pub assigned_engine: String,
    #[serde(default)]
    pub depends_on_indices: Vec<usize>,
    #[serde(default)]
    pub verify_cmd: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionTemplate {
    pub id: String,
    pub name: String,
    pub description: String,
    pub category: String,
    pub built_in: bool,
    pub steps: Vec<MissionTemplateStep>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummaryRow {
    pub cache_key: String,
    pub source_sig: String,
    pub human_title: String,
    pub human_status: String,
    pub model_used: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextBlobHit {
    pub chunk_idx: i64,
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewCard {
    pub id: String,
    pub project: String,
    pub repo_path: String,
    pub source_kind: String, // "git_diff" | "work_order"
    pub source_ref: String,
    pub reviewer_engine: String,
    pub verdict: String, // "safe" | "check" | "blocker"
    pub headline_pt: String,
    pub changes_pt: Vec<String>,
    pub risks_pt: Vec<String>,
    pub files_changed: i64,
    pub lines_added: i64,
    pub lines_removed: i64,
    pub approved: bool,
    pub created_at: String,
}

/// H42-01: Typed outcome for reservation-aware message status updates so protected Relay
/// deliveries can never be silently acknowledged without collector authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkMessageStatusOutcome {
    Updated,
    NotFound,
    ProtectedDeliveryConflict(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct AmbiguousLegacyRearmRecord {
    id: String,
    status: String,
    generation: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentMessageSnapshot {
    #[serde(flatten)]
    pub message: AgentMessage,
    pub delivery_generation: i64,
}

#[derive(Debug, Clone)]
pub struct InboxReadOutcome {
    pub messages: Vec<AgentMessageSnapshot>,
    pub marked_read_ids: Vec<String>,
    pub protected_conflicts: Vec<(String, String)>,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut last_err = None;
        for attempt in 0..5 {
            match Connection::open(path)
                .with_context(|| format!("Failed to open SQLite DB {}", path.display()))
                .and_then(|conn| {
                    // CRITICAL: set busy_timeout FIRST before journal_mode=WAL so concurrent
                    // MCP/hook launches on Windows never fail with immediate SQLITE_BUSY!
                    conn.execute_batch(
                        "
                        PRAGMA busy_timeout = 10000;
                        PRAGMA journal_mode = WAL;
                        PRAGMA synchronous = NORMAL;
                        PRAGMA foreign_keys = ON;
                        ",
                    )?;
                    // M42-02: Register deterministic SQLite scalar function delegating directly to
                    // Rust's `is_synthetic_dispatch_subject` for exact 1-to-1 Unicode whitespace &
                    // case-folding parity across SQL sweep queries and Rust classifiers!
                    conn.create_scalar_function(
                        "equinox_is_synthetic_subject",
                        1,
                        rusqlite::functions::FunctionFlags::SQLITE_UTF8
                            | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
                        |ctx| {
                            let subj = ctx.get::<Option<String>>(0)?.unwrap_or_default();
                            Ok(if crate::master_relay::is_synthetic_dispatch_subject(&subj) {
                                1i64
                            } else {
                                0i64
                            })
                        },
                    )?;
                    // P2-11 + R2-P2-05: Unicode case-folding inside SQLite so non-ASCII & multi-char foldings
                    // (`AÇÃO` == `ação`, `Straße` == `STRASSE`) match identically across list and FTS queries.
                    conn.create_scalar_function(
                        "equinox_lower",
                        1,
                        rusqlite::functions::FunctionFlags::SQLITE_UTF8
                            | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
                        |ctx| {
                            let val = ctx.get::<Option<String>>(0)?.unwrap_or_default();
                            Ok(unicode_casefold(&val))
                        },
                    )?;
                    let canon_db = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
                    let db = Self {
                        conn: Arc::new(Mutex::new(conn)),
                        db_path: Arc::new(canon_db),
                    };
                    db.migrate()?;
                    Ok(db)
                }) {
                Ok(db) => return Ok(db),
                Err(e) => {
                    last_err = Some(e);
                    if attempt < 4 {
                        std::thread::sleep(std::time::Duration::from_millis(120 * (attempt + 1) as u64));
                    }
                }
            }
        }
        Err(last_err.unwrap())
    }

    fn migrate(&self) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        // H39-01: Run the ENTIRE schema initialization, PRAGMA-guarded column migration,
        // provenance backfill, Cycle 37 reconciliation, AND `message_deliveries` orphan repair +
        // backfill inside ONE `BEGIN IMMEDIATE` transaction so concurrent `Db::open()` calls can
        // NEVER interleave with live revocation/reservation or resurrect a revoked delivery!
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS memories (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                scope TEXT NOT NULL,
                title TEXT NOT NULL,
                content TEXT NOT NULL,
                source_provider TEXT NOT NULL,
                tags TEXT NOT NULL DEFAULT '[]',
                pinned INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
                id UNINDEXED,
                title,
                content,
                scope,
                tags
            );

            CREATE TRIGGER IF NOT EXISTS memories_ai AFTER INSERT ON memories BEGIN
                INSERT INTO memories_fts(id, title, content, scope, tags)
                VALUES (new.id, new.title, new.content, new.scope, new.tags);
            END;

            CREATE TRIGGER IF NOT EXISTS memories_ad AFTER DELETE ON memories BEGIN
                DELETE FROM memories_fts WHERE id = old.id;
            END;

            CREATE TRIGGER IF NOT EXISTS memories_au AFTER UPDATE ON memories BEGIN
                DELETE FROM memories_fts WHERE id = old.id;
                INSERT INTO memories_fts(id, title, content, scope, tags)
                VALUES (new.id, new.title, new.content, new.scope, new.tags);
            END;

            CREATE TABLE IF NOT EXISTS work_orders (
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
                finished_at TEXT
            );

            CREATE TABLE IF NOT EXISTS work_order_steps (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                work_order_id TEXT NOT NULL REFERENCES work_orders(id) ON DELETE CASCADE,
                step_no INTEGER NOT NULL,
                actor TEXT NOT NULL,
                tool_name TEXT,
                input_summary TEXT NOT NULL,
                output_summary TEXT NOT NULL,
                duration_ms INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS scheduled_tasks (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                description TEXT NOT NULL,
                source TEXT NOT NULL,
                source_path TEXT,
                tier TEXT NOT NULL,
                provider TEXT NOT NULL,
                escalate_provider TEXT,
                schedule TEXT NOT NULL,
                rrule_raw TEXT,
                enabled INTEGER NOT NULL DEFAULT 0,
                notify_policy TEXT NOT NULL DEFAULT 'always',
                command TEXT,
                prompt TEXT,
                repo_path TEXT,
                last_run_at TEXT,
                last_status TEXT,
                last_scheduled_minute TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS task_runs (
                id TEXT PRIMARY KEY,
                task_id TEXT NOT NULL REFERENCES scheduled_tasks(id) ON DELETE CASCADE,
                tier_used TEXT NOT NULL,
                provider_used TEXT NOT NULL,
                status TEXT NOT NULL,
                escalated INTEGER NOT NULL DEFAULT 0,
                silent INTEGER NOT NULL DEFAULT 0,
                output TEXT NOT NULL,
                local_tokens INTEGER NOT NULL DEFAULT 0,
                frontier_tokens_saved INTEGER NOT NULL DEFAULT 0,
                duration_ms INTEGER NOT NULL DEFAULT 0,
                started_at TEXT NOT NULL,
                finished_at TEXT,
                owner_pid INTEGER
            );

            CREATE TABLE IF NOT EXISTS events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                kind TEXT NOT NULL,
                provider TEXT NOT NULL,
                title TEXT NOT NULL,
                detail TEXT NOT NULL,
                tokens_local INTEGER NOT NULL DEFAULT 0,
                tokens_saved INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS chat_messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                role TEXT NOT NULL,
                mode_requested TEXT NOT NULL,
                provider_used TEXT NOT NULL,
                route_reason TEXT NOT NULL DEFAULT '',
                content TEXT NOT NULL,
                local_tokens INTEGER NOT NULL DEFAULT 0,
                frontier_tokens_saved INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS session_handoffs (
                id TEXT PRIMARY KEY,
                source_provider TEXT NOT NULL,
                source_session_id TEXT,
                target_provider TEXT NOT NULL DEFAULT 'any',
                project TEXT NOT NULL,
                repo_path TEXT NOT NULL,
                worktree_path TEXT,
                git_branch TEXT,
                git_head TEXT,
                title TEXT NOT NULL,
                objective TEXT NOT NULL,
                completed_summary TEXT NOT NULL,
                pending_next_steps TEXT NOT NULL,
                touched_files TEXT NOT NULL DEFAULT '[]',
                git_diff_stat TEXT,
                resume_prompt TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'ready',
                claimed_by TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS session_facets_cache (
                provider TEXT NOT NULL,
                session_id TEXT NOT NULL,
                mtime_secs INTEGER NOT NULL,
                payload_json TEXT NOT NULL,
                PRIMARY KEY (provider, session_id)
            );

            CREATE TABLE IF NOT EXISTS insight_reports (
                id TEXT PRIMARY KEY,
                window_days INTEGER NOT NULL,
                generated_by_model TEXT NOT NULL,
                trigger_source TEXT NOT NULL,
                headline TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                html_path TEXT,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS ssot_rules (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                content TEXT NOT NULL,
                scope TEXT NOT NULL DEFAULT 'global',
                enabled INTEGER NOT NULL DEFAULT 1,
                source TEXT NOT NULL DEFAULT 'user',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS mcp_gateway_servers (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                source_provider TEXT NOT NULL,
                transport TEXT NOT NULL,
                command TEXT,
                args_json TEXT NOT NULL DEFAULT '[]',
                env_json TEXT NOT NULL DEFAULT '{}',
                url TEXT,
                headers_json TEXT NOT NULL DEFAULT '{}',
                enabled INTEGER NOT NULL DEFAULT 1,
                absorbed INTEGER NOT NULL DEFAULT 0,
                tool_count INTEGER NOT NULL DEFAULT 0,
                est_tokens_saved INTEGER NOT NULL DEFAULT 0,
                last_indexed_at TEXT,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS mcp_gateway_tools (
                server_id TEXT NOT NULL REFERENCES mcp_gateway_servers(id) ON DELETE CASCADE,
                server_name TEXT NOT NULL,
                tool_name TEXT NOT NULL,
                description TEXT NOT NULL,
                input_schema_json TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (server_id, tool_name)
            );

            CREATE TABLE IF NOT EXISTS kaizen_experiments (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                kind TEXT NOT NULL,
                hypothesis TEXT NOT NULL,
                action_payload_json TEXT NOT NULL DEFAULT '{}',
                linked_rule_id TEXT,
                status TEXT NOT NULL DEFAULT 'active',
                baseline_avg_tokens INTEGER NOT NULL DEFAULT 0,
                baseline_quality REAL NOT NULL DEFAULT 0,
                baseline_friction REAL NOT NULL DEFAULT 0,
                current_avg_tokens INTEGER NOT NULL DEFAULT 0,
                current_quality REAL NOT NULL DEFAULT 0,
                current_friction REAL NOT NULL DEFAULT 0,
                delta_tokens_pct REAL NOT NULL DEFAULT 0,
                delta_quality REAL NOT NULL DEFAULT 0,
                verdict_note TEXT NOT NULL DEFAULT '',
                started_at TEXT NOT NULL,
                evaluated_at TEXT
            );

            CREATE TABLE IF NOT EXISTS autoresearch_runs (
                id TEXT PRIMARY KEY,
                trigger_source TEXT NOT NULL,
                models_tested_json TEXT NOT NULL,
                tasks_count INTEGER NOT NULL,
                winner_model TEXT NOT NULL,
                results_json TEXT NOT NULL,
                summary_pt TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS agent_file_leases (
                id TEXT PRIMARY KEY,
                repo_path TEXT NOT NULL,
                file_pattern TEXT NOT NULL,
                is_literal INTEGER NOT NULL DEFAULT 0,
                holder_provider TEXT NOT NULL,
                holder_session TEXT NOT NULL,
                reason TEXT NOT NULL DEFAULT '',
                expires_at TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS agent_messages (
                id TEXT PRIMARY KEY,
                from_provider TEXT NOT NULL,
                to_provider TEXT NOT NULL,
                project TEXT NOT NULL DEFAULT 'global',
                subject TEXT NOT NULL,
                body TEXT NOT NULL,
                thread_id TEXT NOT NULL,
                kind TEXT NOT NULL DEFAULT 'note',
                session_outcome TEXT,
                status TEXT NOT NULL DEFAULT 'unread',
                created_at TEXT NOT NULL,
                checkout_canon_key TEXT,
                checkout_requires_git INTEGER,
                checkout_state TEXT,
                created_at_ns INTEGER,
                execution_verified INTEGER NOT NULL DEFAULT 0,
                rearmed_at_ns INTEGER,
                rearm_after_rowid INTEGER,
                delivery_generation INTEGER NOT NULL DEFAULT 0,
                rearm_provenance TEXT
            );

            CREATE TABLE IF NOT EXISTS spawned_sessions (
                id TEXT PRIMARY KEY,
                target_provider TEXT NOT NULL,
                requested_by TEXT NOT NULL,
                model TEXT,
                repo_path TEXT NOT NULL,
                project TEXT NOT NULL DEFAULT 'global',
                title TEXT NOT NULL,
                prompt TEXT NOT NULL,
                mode TEXT NOT NULL DEFAULT 'cli_autonomous',
                status TEXT NOT NULL DEFAULT 'queued',
                external_session_id TEXT,
                output_summary TEXT,
                error TEXT,
                created_at TEXT NOT NULL,
                started_at TEXT,
                finished_at TEXT,
                delivered_msg_ids TEXT NOT NULL DEFAULT '[]',
                delivered_msg_generations TEXT NOT NULL DEFAULT '{}',
                delivery_trusted INTEGER NOT NULL DEFAULT 0,
                state_updated_at TEXT,
                checkout_canon_key TEXT,
                checkout_requires_git INTEGER,
                claim_token TEXT,
                claim_expires_at TEXT,
                spawn_notification_msg_id TEXT,
                created_at_ns INTEGER,
                legacy_unclaimed INTEGER NOT NULL DEFAULT 0,
                legacy_unclaimed_verified INTEGER NOT NULL DEFAULT 0,
                execution_started INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS known_checkouts (
                raw_norm TEXT PRIMARY KEY,
                repo_path TEXT NOT NULL,
                display_name TEXT,
                had_own_git_root INTEGER NOT NULL DEFAULT 0,
                had_own_git_root_source TEXT NOT NULL DEFAULT 'unknown',
                checkout_canon_key TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS known_checkout_aliases (
                raw_norm TEXT NOT NULL,
                alias TEXT NOT NULL,
                PRIMARY KEY (raw_norm, alias)
            );

            CREATE TABLE IF NOT EXISTS message_deliveries (
                msg_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'active',
                updated_at TEXT NOT NULL,
                delivery_generation INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS message_delivery_rearms (
                msg_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                rearmed_at TEXT NOT NULL,
                rearmed_at_ns INTEGER,
                rearmed_generation INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (msg_id, session_id)
            );

            CREATE TABLE IF NOT EXISTS schema_meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS missions (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                objective TEXT NOT NULL,
                repo_path TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'active',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS mission_nodes (
                id TEXT PRIMARY KEY,
                mission_id TEXT NOT NULL REFERENCES missions(id) ON DELETE CASCADE,
                title TEXT NOT NULL,
                spec TEXT NOT NULL,
                files_hint TEXT NOT NULL DEFAULT '[]',
                verify_cmd TEXT,
                assigned_engine TEXT NOT NULL DEFAULT 'local',
                depends_on TEXT NOT NULL DEFAULT '[]',
                status TEXT NOT NULL DEFAULT 'ready',
                work_order_id TEXT,
                output_summary TEXT,
                position_idx INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS mission_templates (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                description TEXT NOT NULL,
                category TEXT NOT NULL DEFAULT 'squad',
                built_in INTEGER NOT NULL DEFAULT 0,
                steps_json TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS session_summaries (
                cache_key TEXT PRIMARY KEY,
                source_sig TEXT NOT NULL,
                human_title TEXT NOT NULL,
                human_status TEXT NOT NULL,
                model_used TEXT NOT NULL DEFAULT 'deterministic',
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS context_blobs (
                id TEXT PRIMARY KEY,
                label TEXT NOT NULL,
                raw_chars INTEGER NOT NULL DEFAULT 0,
                chunk_count INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS context_blobs_fts USING fts5(
                blob_id UNINDEXED,
                chunk_idx UNINDEXED,
                body,
                tokenize = 'unicode61'
            );

            CREATE TABLE IF NOT EXISTS ingested_sessions (
                session_key TEXT PRIMARY KEY,
                provider TEXT NOT NULL,
                project TEXT NOT NULL,
                last_active_at TEXT NOT NULL,
                ingested_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS review_cards (
                id TEXT PRIMARY KEY,
                project TEXT NOT NULL,
                repo_path TEXT NOT NULL,
                source_kind TEXT NOT NULL,
                source_ref TEXT NOT NULL,
                reviewer_engine TEXT NOT NULL,
                verdict TEXT NOT NULL,
                headline_pt TEXT NOT NULL,
                changes_json TEXT NOT NULL DEFAULT '[]',
                risks_json TEXT NOT NULL DEFAULT '[]',
                files_changed INTEGER NOT NULL DEFAULT 0,
                lines_added INTEGER NOT NULL DEFAULT 0,
                lines_removed INTEGER NOT NULL DEFAULT 0,
                approved INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS arena_tasks (
                id TEXT PRIMARY KEY,
                suite TEXT NOT NULL,
                title TEXT NOT NULL,
                category TEXT NOT NULL,
                prompt TEXT NOT NULL,
                must_contain_json TEXT NOT NULL DEFAULT '[]',
                must_not_contain_json TEXT NOT NULL DEFAULT '[]',
                require_json INTEGER NOT NULL DEFAULT 0,
                max_words INTEGER,
                weight INTEGER NOT NULL DEFAULT 2,
                enabled INTEGER NOT NULL DEFAULT 1,
                is_builtin INTEGER NOT NULL DEFAULT 0,
                curated_by TEXT NOT NULL DEFAULT 'builtin',
                local_only INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS arena_runs (
                id TEXT PRIMARY KEY,
                suite TEXT NOT NULL,
                winner_model TEXT,
                summary_pt TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS adaptive_profiles (
                provider TEXT NOT NULL,
                local_model TEXT NOT NULL,
                current_level INTEGER NOT NULL DEFAULT 1,
                sweet_spot_level INTEGER,
                probe_level INTEGER,
                manual_override_level INTEGER,
                consecutive_wins INTEGER NOT NULL DEFAULT 0,
                consecutive_losses INTEGER NOT NULL DEFAULT 0,
                probe_wins INTEGER NOT NULL DEFAULT 0,
                total_runs INTEGER NOT NULL DEFAULT 0,
                total_net_roi_usd REAL NOT NULL DEFAULT 0.0,
                last_transition_reason TEXT NOT NULL DEFAULT '',
                cooldown_until TEXT,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (provider, local_model)
            );

            CREATE TABLE IF NOT EXISTS adaptive_trajectory (
                id TEXT PRIMARY KEY,
                work_order_id TEXT NOT NULL UNIQUE,
                provider TEXT NOT NULL,
                local_model TEXT NOT NULL,
                level INTEGER NOT NULL,
                task_category TEXT NOT NULL,
                repo_path TEXT NOT NULL DEFAULT '',
                files_json TEXT NOT NULL DEFAULT '[]',
                files_count INTEGER NOT NULL DEFAULT 0,
                spec_chars INTEGER NOT NULL DEFAULT 0,
                duration_ms INTEGER NOT NULL DEFAULT 0,
                quality_score INTEGER NOT NULL DEFAULT 0,
                verify_passed INTEGER,
                applied INTEGER NOT NULL DEFAULT 0,
                first_pass_ok INTEGER NOT NULL DEFAULT 0,
                rework_detected INTEGER NOT NULL DEFAULT 0,
                rework_reason TEXT,
                gross_saved_usd REAL NOT NULL DEFAULT 0.0,
                spec_review_cost_usd REAL NOT NULL DEFAULT 0.0,
                rework_cost_usd REAL NOT NULL DEFAULT 0.0,
                energy_cost_usd REAL NOT NULL DEFAULT 0.0,
                net_roi_usd REAL NOT NULL DEFAULT 0.0,
                system_load_level TEXT NOT NULL DEFAULT 'calm',
                gpu_util_pct INTEGER,
                ram_used_pct INTEGER NOT NULL DEFAULT 0,
                cpu_load_pct INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS telemetry_sent_cursor (
                work_order_id TEXT PRIMARY KEY,
                obs_id TEXT NOT NULL,
                sent_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_memories_scope_kind ON memories(scope, kind);
            CREATE INDEX IF NOT EXISTS idx_work_orders_status ON work_orders(status, created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_task_runs_task ON task_runs(task_id, started_at DESC);
            CREATE INDEX IF NOT EXISTS idx_events_created ON events(created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_handoffs_project_status ON session_handoffs(project, status, created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_insights_created ON insight_reports(created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_leases_expires ON agent_file_leases(expires_at);
            CREATE INDEX IF NOT EXISTS idx_agent_msgs_to ON agent_messages(to_provider, status, created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_agent_msgs_status_created ON agent_messages(status, created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_agent_msgs_status_from_to_created ON agent_messages(status, from_provider, to_provider, created_at);
            CREATE INDEX IF NOT EXISTS idx_agent_msgs_lower_pair_created ON agent_messages(LOWER(from_provider), LOWER(to_provider), created_at DESC, id DESC);
            CREATE INDEX IF NOT EXISTS idx_message_deliveries_session ON message_deliveries(session_id);
            CREATE INDEX IF NOT EXISTS idx_spawned_sessions_status ON spawned_sessions(status, created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_mission_nodes_mid ON mission_nodes(mission_id, position_idx);
            CREATE INDEX IF NOT EXISTS idx_adaptive_traj_pm ON adaptive_trajectory(provider, local_model, created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_adaptive_traj_created ON adaptive_trajectory(created_at DESC);
            "#,
        )?;

        // M38-06 + H39-01: Explicit PRAGMA-guarded additive migrations inside `tx` propagating
        // genuine SQLite errors and returning `true` when the column was newly added!
        let ensure_column = |table: &str, col: &str, ddl: &str| -> Result<bool> {
            let mut stmt = tx.prepare(&format!("PRAGMA table_info({table})"))?;
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            if !cols.iter().any(|c| c == col) {
                tx.execute(ddl, [])?;
                return Ok(true);
            }
            Ok(false)
        };
        let mut added_claim_token = false;
        let mut added_legacy_unclaimed = false;
        let mut added_legacy_unclaimed_verified = false;
        let mut added_known_source = false;
        let mut added_rearm_after_rowid = false;
        let mut added_delivery_generation = false;
        let mut added_md_generation = false;
        for (table, col, ddl) in [
            ("work_orders", "local_model", "ALTER TABLE work_orders ADD COLUMN local_model TEXT NOT NULL DEFAULT ''"),
            ("work_orders", "task_category", "ALTER TABLE work_orders ADD COLUMN task_category TEXT NOT NULL DEFAULT 'other'"),
            ("work_orders", "duration_ms", "ALTER TABLE work_orders ADD COLUMN duration_ms INTEGER NOT NULL DEFAULT 0"),
            ("work_orders", "diff_lines_added", "ALTER TABLE work_orders ADD COLUMN diff_lines_added INTEGER NOT NULL DEFAULT 0"),
            ("work_orders", "diff_lines_removed", "ALTER TABLE work_orders ADD COLUMN diff_lines_removed INTEGER NOT NULL DEFAULT 0"),
            ("work_orders", "tool_errors", "ALTER TABLE work_orders ADD COLUMN tool_errors INTEGER NOT NULL DEFAULT 0"),
            ("work_orders", "quality_score", "ALTER TABLE work_orders ADD COLUMN quality_score INTEGER NOT NULL DEFAULT 0"),
            ("work_orders", "audit_report", "ALTER TABLE work_orders ADD COLUMN audit_report TEXT"),
            ("work_orders", "verified_patch_sha256", "ALTER TABLE work_orders ADD COLUMN verified_patch_sha256 TEXT"),
            ("work_orders", "failure_category", "ALTER TABLE work_orders ADD COLUMN failure_category TEXT"),
            ("arena_tasks", "curated_by", "ALTER TABLE arena_tasks ADD COLUMN curated_by TEXT NOT NULL DEFAULT 'builtin'"),
            ("arena_tasks", "local_only", "ALTER TABLE arena_tasks ADD COLUMN local_only INTEGER NOT NULL DEFAULT 0"),
            ("events", "work_order_id", "ALTER TABLE events ADD COLUMN work_order_id TEXT"),
            ("agent_file_leases", "is_literal", "ALTER TABLE agent_file_leases ADD COLUMN is_literal INTEGER NOT NULL DEFAULT 0"),
            ("agent_messages", "kind", "ALTER TABLE agent_messages ADD COLUMN kind TEXT NOT NULL DEFAULT 'note'"),
            ("agent_messages", "session_outcome", "ALTER TABLE agent_messages ADD COLUMN session_outcome TEXT"),
            ("agent_messages", "checkout_canon_key", "ALTER TABLE agent_messages ADD COLUMN checkout_canon_key TEXT"),
            ("agent_messages", "checkout_requires_git", "ALTER TABLE agent_messages ADD COLUMN checkout_requires_git INTEGER"),
            ("agent_messages", "checkout_state", "ALTER TABLE agent_messages ADD COLUMN checkout_state TEXT"),
            ("agent_messages", "created_at_ns", "ALTER TABLE agent_messages ADD COLUMN created_at_ns INTEGER"),
            ("agent_messages", "execution_verified", "ALTER TABLE agent_messages ADD COLUMN execution_verified INTEGER NOT NULL DEFAULT 0"),
            ("agent_messages", "rearmed_at_ns", "ALTER TABLE agent_messages ADD COLUMN rearmed_at_ns INTEGER"),
            ("agent_messages", "rearm_after_rowid", "ALTER TABLE agent_messages ADD COLUMN rearm_after_rowid INTEGER"),
            ("agent_messages", "delivery_generation", "ALTER TABLE agent_messages ADD COLUMN delivery_generation INTEGER NOT NULL DEFAULT 0"),
            ("agent_messages", "rearm_provenance", "ALTER TABLE agent_messages ADD COLUMN rearm_provenance TEXT"),
            ("spawned_sessions", "delivered_msg_ids", "ALTER TABLE spawned_sessions ADD COLUMN delivered_msg_ids TEXT NOT NULL DEFAULT '[]'"),
            ("spawned_sessions", "delivered_msg_generations", "ALTER TABLE spawned_sessions ADD COLUMN delivered_msg_generations TEXT NOT NULL DEFAULT '{}'"),
            ("spawned_sessions", "delivery_trusted", "ALTER TABLE spawned_sessions ADD COLUMN delivery_trusted INTEGER NOT NULL DEFAULT 0"),
            ("spawned_sessions", "state_updated_at", "ALTER TABLE spawned_sessions ADD COLUMN state_updated_at TEXT"),
            ("memories", "repo_key", "ALTER TABLE memories ADD COLUMN repo_key TEXT NOT NULL DEFAULT ''"),
            ("spawned_sessions", "checkout_canon_key", "ALTER TABLE spawned_sessions ADD COLUMN checkout_canon_key TEXT"),
            ("spawned_sessions", "checkout_requires_git", "ALTER TABLE spawned_sessions ADD COLUMN checkout_requires_git INTEGER"),
            ("spawned_sessions", "claim_token", "ALTER TABLE spawned_sessions ADD COLUMN claim_token TEXT"),
            ("spawned_sessions", "claim_expires_at", "ALTER TABLE spawned_sessions ADD COLUMN claim_expires_at TEXT"),
            ("spawned_sessions", "spawn_notification_msg_id", "ALTER TABLE spawned_sessions ADD COLUMN spawn_notification_msg_id TEXT"),
            ("spawned_sessions", "created_at_ns", "ALTER TABLE spawned_sessions ADD COLUMN created_at_ns INTEGER"),
            ("spawned_sessions", "legacy_unclaimed", "ALTER TABLE spawned_sessions ADD COLUMN legacy_unclaimed INTEGER NOT NULL DEFAULT 0"),
            ("spawned_sessions", "legacy_unclaimed_verified", "ALTER TABLE spawned_sessions ADD COLUMN legacy_unclaimed_verified INTEGER NOT NULL DEFAULT 0"),
            ("spawned_sessions", "execution_started", "ALTER TABLE spawned_sessions ADD COLUMN execution_started INTEGER NOT NULL DEFAULT 0"),
            ("message_deliveries", "delivery_generation", "ALTER TABLE message_deliveries ADD COLUMN delivery_generation INTEGER NOT NULL DEFAULT 0"),
            ("message_delivery_rearms", "rearmed_at_ns", "ALTER TABLE message_delivery_rearms ADD COLUMN rearmed_at_ns INTEGER"),
            ("message_delivery_rearms", "rearmed_generation", "ALTER TABLE message_delivery_rearms ADD COLUMN rearmed_generation INTEGER NOT NULL DEFAULT 0"),
            ("known_checkouts", "had_own_git_root_source", "ALTER TABLE known_checkouts ADD COLUMN had_own_git_root_source TEXT NOT NULL DEFAULT 'unknown'"),
            ("scheduled_tasks", "last_scheduled_minute", "ALTER TABLE scheduled_tasks ADD COLUMN last_scheduled_minute TEXT"),
            ("task_runs", "owner_pid", "ALTER TABLE task_runs ADD COLUMN owner_pid INTEGER"),
        ] {
            let added = ensure_column(table, col, ddl)?;
            if table == "spawned_sessions" && col == "claim_token" && added {
                added_claim_token = true;
            }
            if table == "spawned_sessions" && col == "legacy_unclaimed" && added {
                added_legacy_unclaimed = true;
            }
            if table == "spawned_sessions" && col == "legacy_unclaimed_verified" && added {
                added_legacy_unclaimed_verified = true;
            }
            if table == "known_checkouts" && col == "had_own_git_root_source" && added {
                added_known_source = true;
            }
            if table == "agent_messages" && col == "rearm_after_rowid" && added {
                added_rearm_after_rowid = true;
            }
            if table == "agent_messages" && col == "delivery_generation" && added {
                added_delivery_generation = true;
            }
            if table == "message_deliveries" && col == "delivery_generation" && added {
                added_md_generation = true;
            }
        }

        // C20-H01 + C21-H01: Idempotent sensitivity backfill using exact Rust `str::trim()`
        // (handles tabs & Unicode whitespace that SQLite `TRIM()` misses!) so legacy/migrated
        // personal/repo_dna/replay/local/uncertain-provenance rows never lose protection!
        {
            let mut stmt = tx.prepare(
                "SELECT id, suite, curated_by, is_builtin FROM arena_tasks WHERE local_only = 0",
            )?;
            let ids_to_protect: Vec<String> = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1).unwrap_or_default(),
                        r.get::<_, String>(2).unwrap_or_default(),
                        r.get::<_, i64>(3).unwrap_or(0),
                    ))
                })?
                .filter_map(|res| res.ok())
                .filter(|(_, suite, curated_by, is_builtin)| {
                    let s = suite.trim().to_ascii_lowercase();
                    let c = curated_by.trim().to_ascii_lowercase();
                    s == "personal"
                        || matches!(
                            c.as_str(),
                            "repo_dna"
                                | "replay"
                                | "local"
                                | "ai_codesign"
                                | "frontier"
                                | "claude"
                                | "codex"
                                | "gemini"
                        )
                        || (*is_builtin == 0 && !matches!(c.as_str(), "builtin" | "user"))
                })
                .map(|(id, _, _, _)| id)
                .collect();
            drop(stmt);
            for id in ids_to_protect {
                tx.execute(
                    "UPDATE arena_tasks SET local_only = 1 WHERE id = ?1",
                    params![id],
                )?;
            }
        }

        // M39-02 + M39-07: Create sargable nanosecond-timestamp indexes AFTER ensuring columns exist!
        tx.execute_batch(
            r#"
            CREATE INDEX IF NOT EXISTS idx_agent_msgs_lower_pair_created_ns
                ON agent_messages(LOWER(from_provider), LOWER(to_provider), created_at_ns DESC, id DESC);
            CREATE INDEX IF NOT EXISTS idx_spawned_sessions_created_ns
                ON spawned_sessions(created_at_ns DESC, id DESC);
            CREATE INDEX IF NOT EXISTS idx_spawned_sessions_status_created_ns
                ON spawned_sessions(status, created_at_ns ASC, id ASC);
            "#,
        )?;

        // M39-02 + M39-07: Backfill `created_at_ns` for migrated rows BEFORE provenance/rearm checks!
        for table in ["agent_messages", "spawned_sessions"] {
            let mut stmt = tx.prepare(&format!(
                "SELECT id, created_at FROM {table} WHERE created_at_ns IS NULL"
            ))?;
            let pairs: Vec<(String, String)> = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            for (rid, ts) in pairs {
                if let Some(ns) = parse_rfc3339_utc_nanos(&ts) {
                    tx.execute(
                        &format!("UPDATE {table} SET created_at_ns = ?2 WHERE id = ?1"),
                        params![rid, ns],
                    )?;
                }
            }
        }
        {
            let mut stmt = tx.prepare(
                "SELECT msg_id, session_id, rearmed_at FROM message_delivery_rearms WHERE rearmed_at_ns IS NULL",
            )?;
            let r_rows: Vec<(String, String, String)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            for (mid, sid, ts) in r_rows {
                if let Some(ns) = parse_rfc3339_utc_nanos(&ts) {
                    tx.execute(
                        "UPDATE message_delivery_rearms SET rearmed_at_ns = ?3 WHERE msg_id = ?1 AND session_id = ?2",
                        params![mid, sid, ns],
                    )?;
                }
            }
        }

        // Capture prior `legacy_unclaimed_provenance` BEFORE this migration stamps `fresh_c42` so
        // staged Cycle 41 -> Cycle 43 upgrades are never misclassified as native Cycle 42 origins!
        let prior_legacy_prov: Option<String> = tx
            .query_row(
                "SELECT value FROM schema_meta WHERE key = 'legacy_unclaimed_provenance'",
                [],
                |r| r.get(0),
            )
            .optional()?;

        // M39-06 + H40-03 + M41-05: Explicit schema provenance for legacy unclaimed exemptions:
        // - Direct pre-Cycle 38 upgrade (`added_claim_token && added_legacy_unclaimed`): grant BOTH
        //   `legacy_unclaimed = 1` AND `legacy_unclaimed_verified = 1`, recording `verified_pre_c38`.
        // - Direct Cycle 38/39 upgrade (`!added_claim_token && added_legacy_unclaimed`): leave both 0,
        //   recording `verified_post_c38`.
        // - Upgrade from Cycle 40/41 (`!added_legacy_unclaimed && added_legacy_unclaimed_verified`):
        //   record `unverified_c40_c41_upgrade`; revoke any provably post-Cycle-38 rows (where an
        //   earlier/contemporary Relay session already held a `claim_token`), and leave any remaining
        //   unverified `legacy_unclaimed = 1` rows with `legacy_unclaimed_verified = 0` so they CANNOT
        //   auto-authorize unauthenticated completion/ack without explicit recovery/rearm!
        {
            let now_meta_iso = Utc::now().to_rfc3339();
            if added_claim_token && added_legacy_unclaimed {
                tx.execute(
                    "UPDATE spawned_sessions
                     SET legacy_unclaimed = 1, legacy_unclaimed_verified = 1
                     WHERE mode = 'antigravity_queue'
                       AND status IN ('dispatched_to_app', 'running')
                       AND (claim_token IS NULL OR TRIM(claim_token) = '')",
                    [],
                )?;
                tx.execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value, updated_at)
                     VALUES ('legacy_unclaimed_provenance', 'verified_pre_c38', ?1)",
                    params![now_meta_iso],
                )?;
            } else if !added_claim_token && added_legacy_unclaimed {
                tx.execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value, updated_at)
                     VALUES ('legacy_unclaimed_provenance', 'verified_post_c38', ?1)",
                    params![now_meta_iso],
                )?;
            } else if !added_legacy_unclaimed && added_legacy_unclaimed_verified {
                tx.execute(
                    "INSERT OR IGNORE INTO schema_meta (key, value, updated_at)
                     VALUES ('legacy_unclaimed_provenance', 'unverified_c40_c41_upgrade', ?1)",
                    params![now_meta_iso],
                )?;
                let mut stmt = tx.prepare(
                    "SELECT id, rowid, COALESCE(created_at_ns, 0)
                     FROM spawned_sessions
                     WHERE legacy_unclaimed != 0 AND legacy_unclaimed_verified = 0",
                )?;
                let unverified_rows: Vec<(String, i64, i64)> = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                drop(stmt);
                let mut still_unverified: Vec<String> = Vec::new();
                for (sid, s_rowid, s_ns) in unverified_rows {
                    let earlier_claimed_cnt: i64 = tx.query_row(
                        "SELECT COUNT(*) FROM spawned_sessions
                         WHERE mode = 'antigravity_queue'
                           AND claim_token IS NOT NULL AND TRIM(claim_token) != ''
                           AND (
                               (?1 > 0 AND created_at_ns IS NOT NULL AND created_at_ns <= ?1)
                               OR rowid <= ?2
                           )",
                        params![s_ns, s_rowid],
                        |r| r.get(0),
                    )?;
                    if earlier_claimed_cnt > 0 {
                        tx.execute(
                            "UPDATE spawned_sessions
                             SET legacy_unclaimed = 0, legacy_unclaimed_verified = 0
                             WHERE id = ?1",
                            params![sid],
                        )?;
                        tracing::warn!(
                            session_id = %sid,
                            "Revoked invalid historical legacy_unclaimed exemption from Cycle 40/41 migration (earlier claimed sessions prove post-Cycle-38 origin)"
                        );
                    } else {
                        still_unverified.push(sid);
                    }
                }
                if !still_unverified.is_empty() {
                    tracing::warn!(
                        sessions = ?still_unverified,
                        "Found legacy_unclaimed session(s) upgraded from Cycle 40/41 without verified pre-Cycle-38 provenance; automatic tokenless exemption withheld until explicit reauthorization or operator rearm"
                    );
                }
            } else {
                tx.execute(
                    "INSERT OR IGNORE INTO schema_meta (key, value, updated_at)
                     VALUES ('legacy_unclaimed_provenance', 'fresh_c42', ?1)",
                    params![now_meta_iso],
                )?;
            }
        }

        // L32-03 + M38-06: Heal Cycle 31 fresh databases that inadvertently added `delivered_msg_ids`
        // to `work_orders` with explicit error propagation!
        let wo_has_accidental_col = {
            let mut stmt = tx.prepare("PRAGMA table_info(work_orders)")?;
            let names: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            names.iter().any(|c| c == "delivered_msg_ids")
        };
        if wo_has_accidental_col {
            tx.execute("ALTER TABLE work_orders DROP COLUMN delivered_msg_ids", [])?;
        }

        // H36-01 + M36-07 + M38-06 + M39-05 + H39-01: Atomically backfill `known_checkouts`,
        // preserve genuine Git provenance, heal Cycle 37 contaminated standalone non-Git rows, AND
        // repair + backfill `message_deliveries` INSIDE `tx`!
        {
            let mut stmt = tx.prepare(
                "SELECT DISTINCT repo_path, project, checkout_canon_key, checkout_requires_git
                 FROM spawned_sessions
                 WHERE TRIM(COALESCE(repo_path, '')) != ''",
            )?;
            let rows: Vec<(String, String, Option<String>, Option<i64>)> = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            let now_iso = Utc::now().to_rfc3339();
            for (rp, proj, stored_ck, stored_rg) in rows {
                Self::upsert_known_checkout_conn(&tx, &rp, Some(&proj))?;
                let raw_norm = crate::config::normalize_raw_dir_identity(&rp);
                if !raw_norm.is_empty()
                    && stored_ck.as_deref() == Some(raw_norm.as_str())
                    && stored_rg == Some(1)
                {
                    tx.execute(
                        "UPDATE known_checkouts
                         SET had_own_git_root = 1, had_own_git_root_source = 'session_git',
                             checkout_canon_key = ?2, updated_at = ?3
                         WHERE raw_norm = ?1",
                        params![raw_norm, raw_norm, now_iso],
                    )?;
                }
            }
        }
        for sql in [
            "SELECT DISTINCT repo_path FROM agent_file_leases WHERE TRIM(COALESCE(repo_path, '')) != ''",
            "SELECT DISTINCT repo_path FROM work_orders WHERE TRIM(COALESCE(repo_path, '')) != ''",
        ] {
            let mut stmt = tx.prepare(sql)?;
            let paths: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            for rp in paths {
                Self::upsert_known_checkout_conn(&tx, &rp, None)?;
            }
        }
        // M38-06 + M39-05 + M40-05: One-time provenance-aware reconciliation of Cycle 37
        // contaminated standalone non-Git rows (runs ONLY when upgrading from a pre-Cycle 40
        // schema where `had_own_git_root_source` did not exist yet, and preserves any row with
        // confirmed Git evidence in `spawned_sessions` or `agent_messages`!).
        if added_known_source {
            let mut stmt = tx.prepare(
                "SELECT raw_norm, repo_path FROM known_checkouts
                 WHERE had_own_git_root = 1
                   AND COALESCE(had_own_git_root_source, 'unknown') = 'unknown'",
            )?;
            let flagged: Vec<(String, String)> = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            let now_iso = Utc::now().to_rfc3339();
            for (raw_norm, rp) in flagged {
                if crate::config::inspect_git_checkout_state(std::path::Path::new(&rp))
                    != crate::config::GitCheckoutState::ConfirmedNonGit
                {
                    continue;
                }
                let confirmed_sess_git_cnt: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM spawned_sessions
                     WHERE (checkout_canon_key = ?1 OR repo_path = ?2)
                       AND checkout_requires_git = 1",
                    params![raw_norm, rp],
                    |r| r.get(0),
                )?;
                let confirmed_msg_git_cnt: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM agent_messages
                     WHERE (checkout_canon_key = ?1 OR project = ?2)
                       AND checkout_requires_git = 1",
                    params![raw_norm, rp],
                    |r| r.get(0),
                )?;
                if confirmed_sess_git_cnt > 0 || confirmed_msg_git_cnt > 0 {
                    tx.execute(
                        "UPDATE known_checkouts
                         SET had_own_git_root_source = 'preserved_evidence', updated_at = ?2
                         WHERE raw_norm = ?1",
                        params![raw_norm, now_iso],
                    )?;
                    continue;
                }
                let legacy_null_sess_cnt: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM spawned_sessions
                     WHERE (checkout_canon_key = ?1 OR repo_path = ?2)
                       AND checkout_requires_git IS NULL",
                    params![raw_norm, rp],
                    |r| r.get(0),
                )?;
                if legacy_null_sess_cnt > 0 {
                    tx.execute(
                        "UPDATE known_checkouts
                         SET had_own_git_root = 0, had_own_git_root_source = 'reconciled_nongit',
                             updated_at = ?2
                         WHERE raw_norm = ?1",
                        params![raw_norm, now_iso],
                    )?;
                }
            }
        }
        // H39-01 + H38-03 + H39-02 + H40-01 + H40-04 + H41-04 + H42-02 + H42-03 + H43-02 + H43-03 +
        // M40-03 + M42-05 + L43-01:
        // Generation-first, timestamp-independent per-message delivery reconciliation inside ONE
        // `BEGIN IMMEDIATE` transaction!
        // 1. Loads `message_delivery_rearms`, `spawned_sessions`, `message_deliveries`, and
        //    `agent_messages` generation metadata up front.
        // 2. Gives existing, consistent, non-tombstoned `message_deliveries` ownership strict
        //    precedence during legacy conversion (`authoritative_live_owners`), regardless of
        //    equal or rolled-back wall-clock timestamps (`H43-03` Scenario A).
        // 3. Reconciles pre-existing Cycle 41 tombstones (`rearm_after_rowid IS NULL`): restores
        //    ANY consumed status (`read`, `ack`, etc.) when no live post-rearm owner exists and
        //    captures `MAX(rowid)` inside `tx` so rolled-back historical replies never pass (`H43-02`).
        // 4. Classifies superseded sessions deterministically via `rearmed_pairs`,
        //    `authoritative_live_owners`, and monotonic `delivery_generation` — NEVER promoting
        //    historical sessions from timestamps alone (`H43-03` Scenario B) — and prunes orphan
        //    `delivered_msg_generations` entries even on empty-ID sessions (`L43-01`).
        {
            let now_iso = Utc::now().to_rfc3339();
            let now_ns = parse_rfc3339_utc_nanos(&now_iso).unwrap_or(0);
            let migration_max_msg_rowid: i64 = tx.query_row(
                "SELECT COALESCE(MAX(rowid), 0) FROM agent_messages",
                [],
                |r| r.get(0),
            )?;
            let mut rearm_stmt = tx.prepare(
                "SELECT msg_id, session_id, COALESCE(rearmed_at_ns, 0), COALESCE(rearmed_generation, 0)
                 FROM message_delivery_rearms",
            )?;
            let mut rearmed_pairs: std::collections::HashSet<(String, String)> =
                std::collections::HashSet::new();
            let mut rearmed_msg_max_ns: std::collections::HashMap<String, i64> =
                std::collections::HashMap::new();
            let mut rearmed_msg_max_gen: std::collections::HashMap<String, i64> =
                std::collections::HashMap::new();
            let mut has_legacy_gen0_tombstone: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let mut max_explicit_tomb_gen_by_msg: std::collections::HashMap<String, i64> =
                std::collections::HashMap::new();
            let rearm_rows: Vec<(String, String, i64, i64)> = rearm_stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(rearm_stmt);
            for (mid, sid, r_ns, r_gen) in rearm_rows {
                rearmed_pairs.insert((mid.clone(), sid));
                if r_gen == 0 {
                    has_legacy_gen0_tombstone.insert(mid.clone());
                } else if r_gen > 0 {
                    max_explicit_tomb_gen_by_msg
                        .entry(mid.clone())
                        .and_modify(|cur| {
                            if r_gen > *cur {
                                *cur = r_gen;
                            }
                        })
                        .or_insert(r_gen);
                }
                if r_ns > 0 {
                    rearmed_msg_max_ns
                        .entry(mid.clone())
                        .and_modify(|cur| {
                            if r_ns > *cur {
                                *cur = r_ns;
                            }
                        })
                        .or_insert(r_ns);
                }
                let eff_gen = r_gen.max(1);
                rearmed_msg_max_gen
                    .entry(mid)
                    .and_modify(|cur| {
                        if eff_gen > *cur {
                            *cur = eff_gen;
                        }
                    })
                    .or_insert(eff_gen);
            }

            let mut msg_meta_stmt = tx.prepare(
                "SELECT id, COALESCE(rearmed_at_ns, 0), COALESCE(delivery_generation, 0)
                 FROM agent_messages
                 WHERE (rearmed_at_ns IS NOT NULL AND rearmed_at_ns > 0)
                    OR COALESCE(delivery_generation, 0) > 0",
            )?;
            let mut msg_gen_map: std::collections::HashMap<String, i64> =
                std::collections::HashMap::new();
            let msg_meta_rows: Vec<(String, i64, i64)> = msg_meta_stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(msg_meta_stmt);
            for (mid, r_ns, m_gen) in msg_meta_rows {
                if r_ns > 0 {
                    rearmed_msg_max_ns
                        .entry(mid.clone())
                        .and_modify(|cur| {
                            if r_ns > *cur {
                                *cur = r_ns;
                            }
                        })
                        .or_insert(r_ns);
                }
                if m_gen > 0 {
                    msg_gen_map.insert(mid, m_gen);
                }
            }
            for (mid, &t_gen) in &rearmed_msg_max_gen {
                msg_gen_map
                    .entry(mid.clone())
                    .and_modify(|cur| {
                        if t_gen > *cur {
                            *cur = t_gen;
                        }
                    })
                    .or_insert(t_gen);
            }

            let mut sess_stmt = tx.prepare(
                "SELECT id, status, COALESCE(delivered_msg_ids, '[]'),
                        COALESCE(delivered_msg_generations, '{}'),
                        COALESCE(delivery_trusted, 0), COALESCE(execution_started, 0),
                        started_at, COALESCE(state_updated_at, finished_at, created_at),
                        external_session_id, error, created_at, created_at_ns
                 FROM spawned_sessions",
            )?;
            #[allow(clippy::type_complexity)]
            let mut sess_map: std::collections::HashMap<
                String,
                (
                    String,
                    Vec<String>,
                    std::collections::HashMap<String, i64>,
                    bool,
                    bool,
                    bool,
                    String,
                    Option<String>,
                    Option<String>,
                    i64,
                    bool,
                    bool,
                ),
            > = std::collections::HashMap::new();
            let sess_rows = sess_stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, Option<String>>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, String>(10)?,
                        r.get::<_, Option<i64>>(11)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(sess_stmt);
            for (
                sid,
                st,
                ids_json,
                gens_json,
                trusted_i,
                exec_i,
                started_opt,
                ts,
                ext_opt,
                err_opt,
                created_at,
                created_ns_opt,
            ) in sess_rows
            {
                // M47-04: Distinguish absent metadata from JSON parse failure so malformed
                // `delivered_msg_ids` / `delivered_msg_generations` NEVER silently erase protected
                // ledger reservations or skip conflict quarantine!
                let (ids_vec, ids_malformed) = if ids_json.trim().is_empty() {
                    (Vec::new(), false)
                } else {
                    match serde_json::from_str::<Vec<String>>(&ids_json) {
                        Ok(v) => (
                            v.into_iter().filter(|s| !s.trim().is_empty()).collect(),
                            false,
                        ),
                        Err(_) => {
                            let salvaged = serde_json::from_str::<Vec<serde_json::Value>>(&ids_json)
                                .ok()
                                .map(|arr| {
                                    arr.into_iter()
                                        .filter_map(|v| {
                                            v.as_str()
                                                .map(str::trim)
                                                .filter(|s| !s.is_empty())
                                                .map(str::to_string)
                                        })
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default();
                            (salvaged, true)
                        }
                    }
                };
                let (gens_map, gens_malformed) = if gens_json.trim().is_empty() {
                    (std::collections::HashMap::new(), false)
                } else {
                    match serde_json::from_str::<std::collections::HashMap<String, i64>>(&gens_json) {
                        Ok(m) => (m, false),
                        Err(_) => (std::collections::HashMap::new(), true),
                    }
                };
                let has_started = started_opt
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_some();
                let sess_created_ns = created_ns_opt
                    .or_else(|| parse_rfc3339_utc_nanos(&created_at))
                    .unwrap_or(0);
                sess_map.insert(
                    sid,
                    (
                        st,
                        ids_vec,
                        gens_map,
                        trusted_i != 0,
                        exec_i != 0,
                        has_started,
                        ts,
                        ext_opt,
                        err_opt,
                        sess_created_ns,
                        ids_malformed,
                        gens_malformed,
                    ),
                );
            }

            let mut md_stmt = tx.prepare(
                "SELECT msg_id, session_id, status, COALESCE(delivery_generation, 0) FROM message_deliveries",
            )?;
            let md_rows: Vec<(String, String, String, i64)> = md_stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(md_stmt);

            // H43-03 + H44-01 + M44-03 + M45-03 + M46-03 + M47-04: Give EVERY consistent,
            // non-tombstoned durable `message_deliveries` reservation strict precedence, INCLUDING
            // ordinary `eff_msg_gen == 0` rows AND sessions with malformed JSON metadata (ownership
            // cannot be disproved -> preserve reservation, reconstruct valid JSON, quarantine)!
            let mut authoritative_live_owners: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            let mut quarantined_meta_conflicts: Vec<String> = Vec::new();
            let mut dirty_gen_sessions: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let mut reconstructed_session_ids: Vec<(String, String)> = Vec::new();
            let mut reconciled_session_gens: Vec<(String, String, i64)> = Vec::new();
            for (mid, sid, md_st, md_gen) in &md_rows {
                if rearmed_pairs.contains(&(mid.clone(), sid.clone())) {
                    continue;
                }
                if !matches!(
                    md_st.as_str(),
                    "active" | "completed" | "uncertain_timeout" | "failed_after_handoff"
                ) {
                    continue;
                }
                let Some((
                    st,
                    ids_vec,
                    gens_map,
                    trusted,
                    exec_started,
                    has_started,
                    _,
                    _,
                    _,
                    _,
                    ids_malformed,
                    gens_malformed,
                )) = sess_map.get(sid)
                else {
                    continue;
                };
                let listed = ids_vec.iter().any(|x| x == mid);
                let belongs = listed || *ids_malformed;
                let active_or_executed = *trusted
                    || *exec_started
                    || *has_started
                    || matches!(st.as_str(), "queued" | "running" | "dispatched_to_app" | "succeeded");
                if !belongs || !active_or_executed {
                    continue;
                }
                let eff_msg_gen = msg_gen_map.get(mid).copied().unwrap_or(0);
                let md_gen_valid = *md_gen == eff_msg_gen
                    || (eff_msg_gen > 0 && added_md_generation && *md_gen == 0);
                if !md_gen_valid {
                    continue;
                }
                if !listed && *ids_malformed {
                    quarantined_meta_conflicts.push(mid.clone());
                    reconstructed_session_ids.push((sid.clone(), mid.clone()));
                    dirty_gen_sessions.insert(sid.clone());
                }
                if *gens_malformed {
                    quarantined_meta_conflicts.push(mid.clone());
                    reconciled_session_gens.push((sid.clone(), mid.clone(), eff_msg_gen));
                    dirty_gen_sessions.insert(sid.clone());
                } else if let Some(&rec_gen) = gens_map.get(mid) {
                    if rec_gen != eff_msg_gen {
                        quarantined_meta_conflicts.push(mid.clone());
                        reconciled_session_gens.push((sid.clone(), mid.clone(), eff_msg_gen));
                        dirty_gen_sessions.insert(sid.clone());
                    }
                }
                authoritative_live_owners.insert(mid.clone(), sid.clone());
            }
            for (sid, mid) in reconstructed_session_ids {
                if let Some(entry) = sess_map.get_mut(&sid) {
                    if !entry.1.iter().any(|x| x == &mid) {
                        entry.1.push(mid);
                    }
                }
            }
            for (sid, mid, auth_gen) in reconciled_session_gens {
                if let Some(entry) = sess_map.get_mut(&sid) {
                    entry.2.insert(mid, auth_gen);
                }
            }

            // H42-02 + H43-02 + H44-01 + H45-01 + H46-01 + H46-02 + H47-01 + H47-02 + M46-01:
            // Predecessor-aware per-message `rearm_provenance` reconciliation:
            // 1. Direct Cycle 41 ONLY (`added_rearm_after_rowid == true`): auto-recovers ownerless
            //    consumed status & captures `migration_max_msg_rowid` (`'c41_direct_recovered'`).
            // 2. Missing floor (`cur_r_rowid.is_none()`) on ANY post-Cycle-41 schema (`H47-01`!):
            //    NEVER silently reopens consumed status! Preserves status, installs conservative
            //    floor `migration_max_msg_rowid`, records state-bound evidence (`'staged_unverified'`
            //    if non-unread, `'c47_staged_floor_repaired'` if unread).
            // 3. Proven authoritative rows (`H47-02`!): Direct C42 (`cur_r_rowid.is_some()`), native
            //    `fresh_c42`, explicit multi-gen (`>= 2`), explicit C43/C44 gen-1 rearms
            //    (`rearm_recon_ver.is_none() && !is_legacy_gen0_tomb && max_explicit_tomb_gen >= 1`),
            //    already-repaired C45 ownerless/active unread rows, and clean C46 rows preserve BOTH
            //    `status` and `rearm_after_rowid` untouched (`'authoritative'`)!
            // 4. Staged ambiguous/unrepaired rows (un-normalized gen-0 tombstones on C43/C44, C45
            //    queued-owner unread rows or C45 non-unread gen-1 rows, or C46 prior ambiguous rows):
            //    repair `unread` floor safely, NEVER reopen non-unread, record state-bound evidence!
            let rearm_recon_ver: Option<String> = tx
                .query_row(
                    "SELECT value FROM schema_meta WHERE key = 'rearm_reconciliation_version'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            let is_direct_c41_schema = added_rearm_after_rowid;
            let is_direct_c42_schema = !added_rearm_after_rowid && added_delivery_generation;
            let is_fresh_c42_origin = prior_legacy_prov.as_deref() == Some("fresh_c42");
            let is_c45_recon = rearm_recon_ver.as_deref() == Some("c45_authoritative");
            let is_c46_recon = rearm_recon_ver.as_deref() == Some("c46_authoritative");
            let needs_c48_provenance_stamp =
                rearm_recon_ver.as_deref() != Some("c48_authoritative");

            let mut prior_flagged_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for legacy_key in [
                "c45_ambiguous_legacy_rearm_ids",
                "c46_questionable_staged_rearm_ids",
            ] {
                if let Some(raw) = tx
                    .query_row(
                        "SELECT value FROM schema_meta WHERE key = ?1",
                        params![legacy_key],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                {
                    if let Ok(ids) = serde_json::from_str::<Vec<String>>(&raw) {
                        prior_flagged_ids.extend(ids);
                    }
                }
            }

            let existing_amb_raw: Option<String> = tx
                .query_row(
                    "SELECT value FROM schema_meta WHERE key = 'c47_ambiguous_legacy_rearms'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            let mut ambiguous_records: Vec<AmbiguousLegacyRearmRecord> = existing_amb_raw
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            let mut amb_records_changed = false;
            let mut questionable_staged_owner_ids: Vec<String> = Vec::new();

            for (mid, &tomb_gen) in &rearmed_msg_max_gen {
                let tomb_ns = rearmed_msg_max_ns.get(mid).copied().unwrap_or(0);
                let is_legacy_gen0_tomb = has_legacy_gen0_tombstone.contains(mid);
                let max_explicit_tomb_gen = max_explicit_tomb_gen_by_msg.get(mid).copied().unwrap_or(0);
                #[allow(clippy::type_complexity)]
                let msg_state_opt: Option<(String, Option<i64>, Option<i64>, i64, Option<String>)> = tx
                    .query_row(
                        "SELECT status, rearmed_at_ns, rearm_after_rowid, COALESCE(delivery_generation, 0), rearm_provenance
                         FROM agent_messages WHERE id = ?1",
                        params![mid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .optional()?;
                if let Some((m_status, cur_r_ns, cur_r_rowid, cur_gen, cur_prov)) = msg_state_opt {
                    let target_gen = cur_gen.max(tomb_gen).max(1);
                    msg_gen_map.insert(mid.clone(), target_gen);
                    let live_owner_opt = authoritative_live_owners.get(mid).cloned();
                    let live_owner_is_queued = live_owner_opt
                        .as_deref()
                        .and_then(|sid| sess_map.get(sid))
                        .map(|entry| entry.0 == "queued")
                        .unwrap_or(false);
                    // H47-01: Auto-reopening consumed status is restricted EXCLUSIVELY to proven
                    // direct Cycle 41 schema upgrades (`added_rearm_after_rowid == true`)!
                    let missing_floor_post_c41 = !is_direct_c41_schema && cur_r_rowid.is_none();
                    // H47-02: Proven explicit gen-1 rearms on Cycle 43/44 (`rearm_recon_ver.is_none()`
                    // AND `!is_legacy_gen0_tomb`) have authentic floors — NEVER clobber them!
                    let is_proven_explicit_c43_c44_gen1 = rearm_recon_ver.is_none()
                        && !is_legacy_gen0_tomb
                        && max_explicit_tomb_gen >= 1
                        && cur_r_rowid.is_some();
                    let is_authoritative_explicit = !missing_floor_post_c41
                        && (is_direct_c42_schema
                            || is_fresh_c42_origin
                            || cur_gen >= 2
                            || max_explicit_tomb_gen >= 2
                            || is_proven_explicit_c43_c44_gen1);
                    let is_staged_unclassified = !is_direct_c41_schema
                        && !is_authoritative_explicit
                        && cur_prov.is_none()
                        && cur_gen <= 1
                        && max_explicit_tomb_gen <= 1
                        && (missing_floor_post_c41
                            || (rearm_recon_ver.is_none() && is_legacy_gen0_tomb)
                            || (is_c45_recon && (m_status != "unread" || live_owner_is_queued))
                            || (is_c46_recon && prior_flagged_ids.contains(mid)));

                    if is_direct_c41_schema
                        || missing_floor_post_c41
                        || is_staged_unclassified
                        || cur_r_ns.is_none()
                        || cur_gen < target_gen
                        || cur_prov.is_none()
                    {
                        let eff_r_ns = cur_r_ns.unwrap_or(if tomb_ns > 0 { tomb_ns } else { now_ns });
                        let (next_status, next_floor, next_prov) = if is_direct_c41_schema {
                            let st = if live_owner_opt.is_none() && m_status != "unread" {
                                "unread"
                            } else {
                                m_status.as_str()
                            };
                            (st, migration_max_msg_rowid, "c41_direct_recovered")
                        } else if missing_floor_post_c41 || is_staged_unclassified {
                            if m_status == "unread" {
                                (
                                    "unread",
                                    cur_r_rowid.unwrap_or(0).max(migration_max_msg_rowid),
                                    "c47_staged_floor_repaired",
                                )
                            } else {
                                // H46-01 + H47-01 + M46-01: NEVER silently reopen staged or NULL-floor
                                // post-Cycle-41 `ack`/`read`! Preserve status, install conservative floor
                                // if NULL (or keep existing floor), and record state-bound evidence!
                                let rec = AmbiguousLegacyRearmRecord {
                                    id: mid.clone(),
                                    status: m_status.clone(),
                                    generation: target_gen,
                                };
                                if !ambiguous_records.iter().any(|r| r.id == rec.id) {
                                    ambiguous_records.push(rec);
                                    amb_records_changed = true;
                                }
                                if live_owner_opt.is_some() {
                                    questionable_staged_owner_ids.push(mid.clone());
                                }
                                (
                                    m_status.as_str(),
                                    cur_r_rowid.unwrap_or(migration_max_msg_rowid),
                                    "staged_unverified",
                                )
                            }
                        } else {
                            // Direct C42, fresh C42, explicit C43/C44 gen-1, mixed `[0,2]`, or
                            // already-classified/repaired row: preserve exact status & floor!
                            let prov = cur_prov.as_deref().unwrap_or("authoritative");
                            (
                                m_status.as_str(),
                                cur_r_rowid.unwrap_or(migration_max_msg_rowid),
                                prov,
                            )
                        };
                        tx.execute(
                            "UPDATE agent_messages
                             SET status = ?2,
                                 rearmed_at_ns = ?3,
                                 rearm_after_rowid = ?4,
                                 delivery_generation = ?5,
                                 rearm_provenance = ?6
                             WHERE id = ?1",
                            params![mid, next_status, eff_r_ns, next_floor, target_gen, next_prov],
                        )?;
                    }
                    if is_legacy_gen0_tomb {
                        // H45-01 B: When a newer explicit generation (> 1) already exists, normalize
                        // historical gen-0 tombstones strictly to `1` (NEVER rewriting history to `2`!).
                        let tomb_norm_gen = if max_explicit_tomb_gen > 0 { 1 } else { target_gen };
                        tx.execute(
                            "UPDATE message_delivery_rearms
                             SET rearmed_generation = ?2
                             WHERE msg_id = ?1 AND COALESCE(rearmed_generation, 0) = 0",
                            params![mid, tomb_norm_gen],
                        )?;
                    }
                    if let Some(owner_sid) = live_owner_opt {
                        tx.execute(
                            "UPDATE message_deliveries SET delivery_generation = ?2 WHERE msg_id = ?1 AND session_id = ?3",
                            params![mid, target_gen, owner_sid],
                        )?;
                        if let Some(entry) = sess_map.get_mut(&owner_sid) {
                            let prev = entry.2.insert(mid.clone(), target_gen);
                            if prev != Some(target_gen) {
                                dirty_gen_sessions.insert(owner_sid);
                            }
                        }
                    }
                }
            }
            if amb_records_changed {
                ambiguous_records.sort_by(|a, b| a.id.cmp(&b.id));
                let ev_json =
                    serde_json::to_string(&ambiguous_records).unwrap_or_else(|_| "[]".into());
                tx.execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value, updated_at)
                     VALUES ('c47_ambiguous_legacy_rearms', ?1, ?2)",
                    params![ev_json, now_iso],
                )?;
                tracing::warn!(
                    records = ?ambiguous_records,
                    "Preserved state-bound evidence of staged legacy rearmed mission(s) with non-unread status; operator may invoke `/rearm` with matching expected_generation"
                );
            }
            if needs_c48_provenance_stamp {
                if !questionable_staged_owner_ids.is_empty() {
                    questionable_staged_owner_ids.sort();
                    questionable_staged_owner_ids.dedup();
                    let ev_json = serde_json::to_string(&questionable_staged_owner_ids)
                        .unwrap_or_else(|_| "[]".into());
                    tx.execute(
                        "INSERT OR REPLACE INTO schema_meta (key, value, updated_at)
                         VALUES ('c46_questionable_staged_rearm_ids', ?1, ?2)",
                        params![ev_json, now_iso],
                    )?;
                    tracing::warn!(
                        msg_ids = ?questionable_staged_owner_ids,
                        "Preserved questionable staged reservation(s) with non-unread status for explicit operator review/rearm"
                    );
                }
                tx.execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value, updated_at)
                     VALUES ('rearm_reconciliation_version', 'c48_authoritative', ?1)",
                    params![now_iso],
                )?;
            }

            // H43-03 + H44-01: Also promote authoritative live owners for rearmed missions whose
            // generation came from `agent_messages.delivery_generation > 0` directly.
            for (mid, &m_gen) in &msg_gen_map {
                if m_gen > 0 {
                    if let Some(owner_sid) = authoritative_live_owners.get(mid) {
                        if let Some(entry) = sess_map.get_mut(owner_sid) {
                            let prev = entry.2.insert(mid.clone(), m_gen);
                            if prev != Some(m_gen) {
                                dirty_gen_sessions.insert(owner_sid.clone());
                            }
                        }
                    }
                }
            }

            // H43-03 + H44-01 + M44-03: Strict ledger-authoritative superseded classification!
            // - Exact `(msg_id, session_id)` tombstone -> ALWAYS superseded.
            // - When `msg_gen > 0`: ONLY the consistent existing durable `message_deliveries` owner
            //   (`authoritative_live_owners`) survives! Session JSON alone (`delivered_msg_generations`)
            //   can NEVER resurrect an absent ledger owner or fabricate future generations!
            let is_superseded_by_rearm = |mid: &str,
                                          sid: &str,
                                          _sess_gens: &std::collections::HashMap<String, i64>|
             -> bool {
                if rearmed_pairs.contains(&(mid.to_string(), sid.to_string())) {
                    return true;
                }
                let msg_gen = msg_gen_map
                    .get(mid)
                    .copied()
                    .or_else(|| rearmed_msg_max_gen.get(mid).copied())
                    .unwrap_or(0);
                if msg_gen > 0 {
                    return authoritative_live_owners.get(mid).map(|s| s.as_str()) != Some(sid);
                }
                false
            };

            // H42-03 + H43-03 + L43-01: Strip superseded message IDs AND prune orphan generation
            // entries from EVERY `spawned_sessions` row (even when `ids_vec` is already empty!)
            // and persist newly stamped authoritative owner generations in the same transaction.
            for (
                sid,
                (_, ids_vec, gens_map, trusted, _, _, _, _, _, _, ids_malformed, gens_malformed),
            ) in sess_map.iter_mut()
            {
                let mut kept_ids = Vec::with_capacity(ids_vec.len());
                let mut removed_any = false;
                for mid in ids_vec.iter() {
                    if is_superseded_by_rearm(mid, sid, gens_map) {
                        removed_any = true;
                        gens_map.remove(mid);
                    } else {
                        kept_ids.push(mid.clone());
                    }
                }
                let kept_set: std::collections::HashSet<&str> =
                    kept_ids.iter().map(|s| s.as_str()).collect();
                let before_gen_len = gens_map.len();
                gens_map.retain(|k, _| kept_set.contains(k.as_str()));
                let pruned_orphan_gens = gens_map.len() != before_gen_len;
                // M46-03 + M47-04: Reconcile contradictory OR malformed session generation JSON on
                // ANY kept session so untrusted/corrupt JSON can NEVER outlive migration!
                let mut reconciled_kept_gens = false;
                for mid in &kept_ids {
                    let auth_gen = msg_gen_map.get(mid).copied().unwrap_or(0);
                    if *ids_malformed || *gens_malformed {
                        quarantined_meta_conflicts.push(mid.clone());
                    }
                    if *gens_malformed || gens_map.get(mid).copied().is_some_and(|g| g != auth_gen) {
                        gens_map.insert(mid.clone(), auth_gen);
                        quarantined_meta_conflicts.push(mid.clone());
                        reconciled_kept_gens = true;
                    }
                }
                if (*ids_malformed || *gens_malformed) && kept_ids.is_empty() {
                    quarantined_meta_conflicts.push(format!("session:{sid}"));
                }
                let was_dirty_gen =
                    dirty_gen_sessions.contains(sid) || *ids_malformed || *gens_malformed;
                if removed_any || pruned_orphan_gens || reconciled_kept_gens || was_dirty_gen {
                    *ids_vec = kept_ids;
                    let new_ids_json = serde_json::to_string(ids_vec).unwrap_or_else(|_| "[]".into());
                    let new_gens_json = serde_json::to_string(gens_map).unwrap_or_else(|_| "{}".into());
                    let new_trusted: i64 = if ids_vec.is_empty() { 0 } else { 1 };
                    if ids_vec.is_empty() {
                        *trusted = false;
                    }
                    tx.execute(
                        "UPDATE spawned_sessions
                         SET delivered_msg_ids = ?2,
                             delivered_msg_generations = ?3,
                             delivery_trusted = MIN(delivery_trusted, ?4)
                         WHERE id = ?1",
                        params![sid, new_ids_json, new_gens_json, new_trusted],
                    )?;
                }
            }
            if !quarantined_meta_conflicts.is_empty() {
                let existing_q_raw: Option<String> = tx
                    .query_row(
                        "SELECT value FROM schema_meta WHERE key = 'c46_quarantined_metadata_conflicts'",
                        [],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(raw) = existing_q_raw {
                    if let Ok(prev) = serde_json::from_str::<Vec<String>>(&raw) {
                        quarantined_meta_conflicts.extend(prev);
                    }
                }
                quarantined_meta_conflicts.sort();
                quarantined_meta_conflicts.dedup();
                let q_json =
                    serde_json::to_string(&quarantined_meta_conflicts).unwrap_or_else(|_| "[]".into());
                tx.execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value, updated_at)
                     VALUES ('c46_quarantined_metadata_conflicts', ?1, ?2)",
                    params![q_json, now_iso],
                )?;
                tracing::warn!(
                    msg_ids = ?quarantined_meta_conflicts,
                    "Preserved protected ledger reservation(s) with contradictory session generation JSON and reconciled session metadata"
                );
            }

            let compute_delivery_status =
                |st: &str, ext_opt: &Option<String>, err_opt: &Option<String>| -> &'static str {
                    match st {
                        "succeeded" => "completed",
                        "failed" => {
                            let no_ext = ext_opt
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .is_none();
                            let is_timeout = err_opt
                                .as_deref()
                                .map(|e| e.starts_with("Timeout"))
                                .unwrap_or(false);
                            if no_ext && is_timeout {
                                "uncertain_timeout"
                            } else {
                                "failed_after_handoff"
                            }
                        }
                        _ => "active",
                    }
                };

            for (mid, sid, cur_d_status, cur_d_gen) in md_rows {
                let keep = if let Some((
                    st,
                    ids_vec,
                    gens_map,
                    trusted,
                    exec_started,
                    has_started,
                    _,
                    ext_opt,
                    err_opt,
                    _,
                    _,
                    _,
                )) = sess_map.get(&sid)
                {
                    if is_superseded_by_rearm(&mid, &sid, gens_map) {
                        false
                    } else {
                        let belongs_to_session = ids_vec.iter().any(|x| x == &mid);
                        let active_or_executed = *trusted
                            || *exec_started
                            || *has_started
                            || matches!(st.as_str(), "queued" | "running" | "dispatched_to_app" | "succeeded");
                        if belongs_to_session && active_or_executed {
                            let expected_status = compute_delivery_status(st, ext_opt, err_opt);
                            // M46-03: Always anchor ledger generation to authoritative `msg_gen_map`
                            // (defaulting to 0 for unrearmed missions) so contradictory session JSON
                            // can NEVER promote an ordinary generation-0 ledger row!
                            let expected_gen = msg_gen_map.get(&mid).copied().unwrap_or(0);
                            let need_status = cur_d_status != expected_status
                                && (cur_d_status == "active"
                                    || (cur_d_status == "completed" && st == "failed"));
                            let need_gen = cur_d_gen != expected_gen;
                            if need_status || need_gen {
                                let final_status = if need_status {
                                    expected_status
                                } else {
                                    cur_d_status.as_str()
                                };
                                tx.execute(
                                    "UPDATE message_deliveries
                                     SET status = ?2, delivery_generation = ?3, updated_at = ?4
                                     WHERE msg_id = ?1",
                                    params![mid, final_status, expected_gen, now_iso],
                                )?;
                            }
                            true
                        } else {
                            false
                        }
                    }
                } else {
                    false
                };
                if !keep {
                    tx.execute("DELETE FROM message_deliveries WHERE msg_id = ?1", params![mid])?;
                }
            }

            // Deterministic newest-first ordering when backfilling non-rearmed historical deliveries
            let mut ordered_sessions: Vec<(&String, _)> = sess_map.iter().collect();
            ordered_sessions.sort_by(|a, b| b.1.9.cmp(&a.1.9).then_with(|| b.0.cmp(a.0)));
            for (
                sid,
                (st, ids_vec, gens_map, trusted, exec_started, has_started, ts, ext_opt, err_opt, _, _, _),
            ) in ordered_sessions
            {
                if ids_vec.is_empty() {
                    continue;
                }
                let eligible = *trusted
                    || *exec_started
                    || st == "succeeded"
                    || (st == "failed" && *has_started);
                if !eligible {
                    continue;
                }
                let d_status = compute_delivery_status(st, ext_opt, err_opt);
                for mid in ids_vec {
                    if is_superseded_by_rearm(mid, sid, gens_map) {
                        continue;
                    }
                    // M46-03: Use authoritative message generation (NEVER untrusted session JSON!)
                    let d_gen = msg_gen_map.get(mid).copied().unwrap_or(0);
                    tx.execute(
                        "INSERT OR IGNORE INTO message_deliveries (msg_id, session_id, status, updated_at, delivery_generation)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![mid, sid, d_status, ts, d_gen],
                    )?;
                }
            }
        }

        // Idempotent authoritative-ledger sanitation (Codex M3 & M4):
        // 1. Zero legacy failed / unverified offload events directly in SQLite (matching work_order_id first when present).
        // 2. Zero `first_pass_ok`, `gross_saved_usd`, and recalculate `net_roi_usd` on unverified adaptive trajectories.
        // 3. Re-normalize stored historical verified adaptive trajectories to canonical `blended_provider_usd_per_mtok`
        //    (claude=7.50, gemini/antigravity=4.50, codex/other=5.50) so SQLite matches runtime pricing 100%.
        tx.execute_batch(
            r#"
            UPDATE events
            SET tokens_saved = 0
            WHERE kind = 'offload'
              AND tokens_saved > 0
              AND (
                (
                  work_order_id IS NOT NULL
                  AND NOT EXISTS (
                    SELECT 1 FROM work_orders w
                    WHERE w.id = events.work_order_id
                      AND w.status IN ('succeeded', 'applied', 'applying', 'applying_pre', 'applying_post')
                      AND w.verify_passed = 1
                  )
                )
                OR (
                  work_order_id IS NULL
                  AND (
                    title LIKE '%(failed)%'
                    OR title LIKE '%(failed_local)%'
                    OR title LIKE '%(cancelled)%'
                    OR NOT EXISTS (
                      SELECT 1 FROM work_orders w
                      WHERE w.status IN ('succeeded', 'applied', 'applying', 'applying_pre', 'applying_post')
                        AND w.verify_passed = 1
                        AND events.title IN (
                          'Work Order ' || w.title || ' (succeeded)',
                          'Work Order ' || w.title || ' (applied)'
                        )
                    )
                  )
                )
              );

            UPDATE adaptive_trajectory
            SET verify_passed = (
              SELECT w.verify_passed FROM work_orders w WHERE w.id = adaptive_trajectory.work_order_id
            )
            WHERE EXISTS (
              SELECT 1 FROM work_orders w WHERE w.id = adaptive_trajectory.work_order_id
            );

            UPDATE adaptive_trajectory
            SET first_pass_ok = 0,
                gross_saved_usd = 0.0,
                net_roi_usd = ROUND(-(spec_review_cost_usd + rework_cost_usd + energy_cost_usd), 4)
            WHERE (first_pass_ok != 0 OR gross_saved_usd > 0.0 OR net_roi_usd > 0.0)
              AND (
                verify_passed IS NULL
                OR verify_passed != 1
                OR EXISTS (
                  SELECT 1 FROM work_orders w
                  WHERE w.id = adaptive_trajectory.work_order_id
                    AND (w.verify_passed IS NULL OR w.verify_passed != 1 OR w.status NOT IN ('succeeded', 'applied', 'applying', 'applying_pre', 'applying_post'))
                )
              );

            UPDATE adaptive_trajectory
            SET gross_saved_usd = CAST(ROUND(
                  (
                    SELECT (MAX(0, w.frontier_tokens_saved) / 1000000.0) *
                      CASE
                        WHEN LOWER(adaptive_trajectory.provider) LIKE '%claude%' THEN 7.50
                        WHEN LOWER(adaptive_trajectory.provider) LIKE '%gemini%' OR LOWER(adaptive_trajectory.provider) LIKE '%antigravity%' THEN 4.50
                        ELSE 5.50
                      END
                    FROM work_orders w
                    WHERE w.id = adaptive_trajectory.work_order_id
                  ) * 10000.0
                ) AS INTEGER) / 10000.0
            WHERE verify_passed = 1
              AND EXISTS (
              SELECT 1 FROM work_orders w
              WHERE w.id = adaptive_trajectory.work_order_id
                AND w.status IN ('succeeded', 'applied')
                AND w.verify_passed = 1
            );

            UPDATE adaptive_trajectory
            SET net_roi_usd = (
                CAST(ROUND(gross_saved_usd * 10000.0) AS INTEGER)
                - CAST(ROUND(spec_review_cost_usd * 10000.0) AS INTEGER)
                - CAST(ROUND(rework_cost_usd * 10000.0) AS INTEGER)
                - CAST(ROUND(energy_cost_usd * 10000.0) AS INTEGER)
            ) / 10000.0;
            "#,
        )?;
        tx.commit()?;
        Ok(())
    }

    // ---------- MEMORIES ----------

    pub fn insert_memory(&self, item: NewMemory) -> Result<MemoryItem> {
        self.insert_memory_with_repo_key(item, None)
    }

    pub fn insert_memory_with_repo_key(
        &self,
        item: NewMemory,
        repo_key: Option<&str>,
    ) -> Result<MemoryItem> {
        let now = Utc::now().to_rfc3339();
        let id = format!("mem_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let tags_json = serde_json::to_string(&item.tags)?;
        let canon_repo = repo_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(crate::config::canonical_repo_key)
            .unwrap_or_default();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO memories (id, kind, scope, repo_key, title, content, source_provider, tags, pinned, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                id,
                item.kind,
                item.scope,
                canon_repo,
                item.title,
                item.content,
                item.source_provider,
                tags_json,
                if item.pinned { 1 } else { 0 },
                now,
                now
            ],
        )?;
        Ok(MemoryItem {
            id,
            kind: item.kind,
            scope: item.scope,
            repo_key: canon_repo,
            title: item.title,
            content: item.content,
            source_provider: item.source_provider,
            tags: item.tags,
            pinned: item.pinned,
            created_at: now.clone(),
            updated_at: now,
        })
    }

    pub fn list_memories(
        &self,
        scope: Option<&str>,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MemoryItem>> {
        let (items, _) = self.list_memories_paged_scoped(scope, None, kind, false, limit, 0)?;
        Ok(items)
    }

    /// Normalize a memory scope filter symmetrically so `"Equinox"` and `"project:Equinox"` produce
    /// the exact same bare + prefixed lookup variants (and full Unicode case-folding via `equinox_lower`).
    fn memory_scope_variants(raw: &str) -> (bool, String, String) {
        let trimmed = raw.trim();
        let lower_ascii_prefix = trimmed.len() >= 8
            && trimmed
                .as_bytes()
                .get(..8)
                .map(|b| b.eq_ignore_ascii_case(b"project:"))
                .unwrap_or(false);
        let bare = if lower_ascii_prefix {
            trimmed[8..].trim()
        } else {
            trimmed
        };
        if bare.eq_ignore_ascii_case("global") {
            (true, "global".to_string(), "global".to_string())
        } else {
            (false, bare.to_string(), format!("project:{bare}"))
        }
    }

    #[cfg(test)]
    pub fn list_memories_paged(
        &self,
        scope: Option<&str>,
        kind: Option<&str>,
        pinned_only: bool,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<MemoryItem>, i64)> {
        self.list_memories_paged_scoped(scope, None, kind, pinned_only, limit, offset)
    }

    /// R2-P1-06 + R2-P2-05: Stable checkout-scoped memory listing with canonical `repo_key` isolation
    /// (preserves POSIX case; never mixes duplicate checkouts; retains untagged legacy project notes + global)
    /// and deterministic `id ASC` tie-breaker for rock-solid offset pagination.
    pub fn list_memories_paged_scoped(
        &self,
        scope: Option<&str>,
        repo_key: Option<&str>,
        kind: Option<&str>,
        pinned_only: bool,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<MemoryItem>, i64)> {
        let conn = self.conn.lock().unwrap();
        let mut where_sql = String::from("WHERE 1=1");
        let mut bind_vals: Vec<String> = Vec::new();
        let canon_repo = repo_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(crate::config::canonical_repo_key)
            .filter(|s| !s.is_empty());
        if let Some(rk) = canon_repo {
            if let Some(s) = scope.filter(|s| !s.trim().is_empty()) {
                let (is_global, bare, prefixed) = Self::memory_scope_variants(s);
                if is_global {
                    where_sql.push_str(" AND equinox_lower(scope) = 'global'");
                } else if !bare.is_empty() {
                    // R3-P1-03 + R4: Strict checkout isolation — never admit unkeyed handoffs OR unkeyed
                    // same-name rows (whether stored as `Alpha` or `project:Alpha`) whenever ANY other
                    // checkout (`m2.repo_key != ?`) shares either scope alias!
                    where_sql.push_str(
                        " AND (repo_key = ? OR (repo_key = '' AND equinox_lower(kind) != 'handoff' AND NOT EXISTS (SELECT 1 FROM memories m2 WHERE m2.repo_key != '' AND m2.repo_key != ? AND (equinox_lower(m2.scope) = equinox_lower(?) OR equinox_lower(m2.scope) = equinox_lower(?))) AND (equinox_lower(scope) = equinox_lower(?) OR equinox_lower(scope) = equinox_lower(?))) OR equinox_lower(scope) = 'global')",
                    );
                    bind_vals.push(rk.clone());
                    bind_vals.push(rk);
                    bind_vals.push(bare.clone());
                    bind_vals.push(prefixed.clone());
                    bind_vals.push(bare);
                    bind_vals.push(prefixed);
                } else {
                    where_sql.push_str(" AND (repo_key = ? OR equinox_lower(scope) = 'global')");
                    bind_vals.push(rk);
                }
            } else {
                where_sql.push_str(" AND (repo_key = ? OR equinox_lower(scope) = 'global')");
                bind_vals.push(rk);
            }
        } else if let Some(s) = scope.filter(|s| !s.trim().is_empty()) {
            let (is_global, bare, prefixed) = Self::memory_scope_variants(s);
            if is_global {
                where_sql.push_str(" AND equinox_lower(scope) = 'global'");
            } else if !bare.is_empty() {
                where_sql.push_str(
                    " AND (equinox_lower(scope) = equinox_lower(?) OR equinox_lower(scope) = equinox_lower(?) OR equinox_lower(scope) = 'global')",
                );
                bind_vals.push(bare);
                bind_vals.push(prefixed);
            }
        }
        if let Some(k) = kind.map(str::trim).filter(|k| !k.is_empty()) {
            where_sql.push_str(" AND equinox_lower(kind) = equinox_lower(?)");
            bind_vals.push(k.to_string());
        }
        if pinned_only {
            where_sql.push_str(" AND pinned = 1");
        }

        let count_sql = format!("SELECT COUNT(*) FROM memories {where_sql}");
        let mut count_params: Vec<&dyn rusqlite::ToSql> =
            bind_vals.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
        let total_matching: i64 =
            conn.query_row(&count_sql, count_params.as_slice(), |r| r.get(0))?;

        let sql = format!(
            "SELECT id, kind, scope, title, content, source_provider, tags, pinned, created_at, updated_at, repo_key
             FROM memories {where_sql}
             ORDER BY pinned DESC, updated_at DESC, id ASC
             LIMIT ? OFFSET ?"
        );
        let limit_i64 = limit as i64;
        let offset_i64 = offset as i64;
        count_params.push(&limit_i64);
        count_params.push(&offset_i64);

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(count_params.as_slice(), map_memory_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok((out, total_matching))
    }

    pub fn search_memories(
        &self,
        query: &str,
        scope: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MemoryItem>> {
        let (items, _) = self.search_memories_paged_scoped(query, scope, None, None, false, limit, 0)?;
        Ok(items)
    }

    #[cfg(test)]
    pub fn search_memories_paged(
        &self,
        query: &str,
        scope: Option<&str>,
        kind: Option<&str>,
        pinned_only: bool,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<MemoryItem>, i64)> {
        self.search_memories_paged_scoped(query, scope, None, kind, pinned_only, limit, offset)
    }

    pub fn search_memories_paged_scoped(
        &self,
        query: &str,
        scope: Option<&str>,
        repo_key: Option<&str>,
        kind: Option<&str>,
        pinned_only: bool,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<MemoryItem>, i64)> {
        let tokens: Vec<String> = query
            .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
            .filter(|w| !w.is_empty())
            .map(|w| format!("\"{}\"*", w.replace('"', "")))
            .collect();
        if tokens.is_empty() {
            return self.list_memories_paged_scoped(scope, repo_key, kind, pinned_only, limit, offset);
        }
        let fts_expr = tokens.join(" OR ");
        let conn = self.conn.lock().unwrap();

        let mut where_sql = String::from("WHERE memories_fts MATCH ?");
        let mut bind_vals: Vec<String> = vec![fts_expr];
        let canon_repo = repo_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(crate::config::canonical_repo_key)
            .filter(|s| !s.is_empty());
        if let Some(rk) = canon_repo {
            if let Some(sc) = scope.map(str::trim).filter(|s| !s.is_empty()) {
                let (is_global, bare, prefixed) = Self::memory_scope_variants(sc);
                if is_global {
                    where_sql.push_str(" AND equinox_lower(m.scope) = 'global'");
                } else if !bare.is_empty() {
                    // R3-P1-03 + R4: Strict checkout isolation across both `Alpha` and `project:Alpha` aliases on FTS search too!
                    where_sql.push_str(
                        " AND (m.repo_key = ? OR (m.repo_key = '' AND equinox_lower(m.kind) != 'handoff' AND NOT EXISTS (SELECT 1 FROM memories m2 WHERE m2.repo_key != '' AND m2.repo_key != ? AND (equinox_lower(m2.scope) = equinox_lower(?) OR equinox_lower(m2.scope) = equinox_lower(?))) AND (equinox_lower(m.scope) = equinox_lower(?) OR equinox_lower(m.scope) = equinox_lower(?))) OR equinox_lower(m.scope) = 'global')",
                    );
                    bind_vals.push(rk.clone());
                    bind_vals.push(rk);
                    bind_vals.push(bare.clone());
                    bind_vals.push(prefixed.clone());
                    bind_vals.push(bare);
                    bind_vals.push(prefixed);
                } else {
                    where_sql.push_str(" AND (m.repo_key = ? OR equinox_lower(m.scope) = 'global')");
                    bind_vals.push(rk);
                }
            } else {
                where_sql.push_str(" AND (m.repo_key = ? OR equinox_lower(m.scope) = 'global')");
                bind_vals.push(rk);
            }
        } else if let Some(sc) = scope.map(str::trim).filter(|s| !s.is_empty()) {
            let (is_global, bare, prefixed) = Self::memory_scope_variants(sc);
            if is_global {
                where_sql.push_str(" AND equinox_lower(m.scope) = 'global'");
            } else if !bare.is_empty() {
                where_sql.push_str(
                    " AND (equinox_lower(m.scope) = equinox_lower(?) OR equinox_lower(m.scope) = equinox_lower(?) OR equinox_lower(m.scope) = 'global')",
                );
                bind_vals.push(bare);
                bind_vals.push(prefixed);
            }
        }
        if let Some(k) = kind.map(str::trim).filter(|k| !k.is_empty()) {
            where_sql.push_str(" AND equinox_lower(m.kind) = equinox_lower(?)");
            bind_vals.push(k.to_string());
        }
        if pinned_only {
            where_sql.push_str(" AND m.pinned = 1");
        }

        let count_sql = format!(
            "SELECT COUNT(*) FROM memories_fts f JOIN memories m ON m.id = f.id {where_sql}"
        );
        let mut params_vec: Vec<&dyn rusqlite::ToSql> =
            bind_vals.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
        let total_matching: i64 =
            conn.query_row(&count_sql, params_vec.as_slice(), |r| r.get(0))?;

        let sql = format!(
            "SELECT m.id, m.kind, m.scope, m.title, m.content, m.source_provider, m.tags, m.pinned, m.created_at, m.updated_at, m.repo_key
             FROM memories_fts f
             JOIN memories m ON m.id = f.id
             {where_sql}
             ORDER BY m.pinned DESC, bm25(memories_fts), m.id ASC
             LIMIT ? OFFSET ?"
        );
        let limit_i64 = limit as i64;
        let offset_i64 = offset as i64;
        params_vec.push(&limit_i64);
        params_vec.push(&offset_i64);

        let mut stmt = conn.prepare(&sql)?;
        let iter = stmt.query_map(params_vec.as_slice(), map_memory_row)?;
        let mut out = Vec::new();
        for r in iter {
            out.push(r?);
        }
        Ok((out, total_matching))
    }

    pub fn toggle_memory_pin(&self, id: &str, pinned: bool) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let affected = conn.execute(
            "UPDATE memories SET pinned = ?1, updated_at = ?2 WHERE id = ?3",
            params![if pinned { 1 } else { 0 }, now, id],
        )?;
        Ok(affected > 0)
    }

    pub fn delete_memory(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let affected = conn.execute("DELETE FROM memories WHERE id = ?1", params![id])?;
        Ok(affected > 0)
    }

    pub fn memory_count(&self) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        let c: i64 = conn.query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))?;
        Ok(c)
    }

    // ---------- WORK ORDERS ----------

    pub fn insert_work_order(&self, wo: &WorkOrder) -> Result<()> {
        let files_json = serde_json::to_string(&wo.files_hint)?;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO work_orders (
                id, title, spec, repo_path, files_hint, verify_cmd, use_worktree,
                worktree_path, branch_name, requested_by, assigned_engine, escalate_to,
                status, max_steps, steps_taken, local_tokens_in, local_tokens_out,
                frontier_tokens_saved, verify_passed, verify_output, git_diff, summary, error,
                local_model, task_category, duration_ms, diff_lines_added, diff_lines_removed,
                tool_errors, quality_score, audit_report, verified_patch_sha256, failure_category,
                created_at, started_at, finished_at
            ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33,?34,?35,?36)",
            params![
                wo.id,
                wo.title,
                wo.spec,
                wo.repo_path,
                files_json,
                wo.verify_cmd,
                if wo.use_worktree { 1 } else { 0 },
                wo.worktree_path,
                wo.branch_name,
                wo.requested_by,
                wo.assigned_engine,
                wo.escalate_to,
                wo.status,
                wo.max_steps,
                wo.steps_taken,
                wo.local_tokens_in,
                wo.local_tokens_out,
                wo.frontier_tokens_saved,
                wo.verify_passed.map(|b| if b { 1 } else { 0 }),
                wo.verify_output,
                wo.git_diff,
                wo.summary,
                wo.error,
                wo.local_model,
                wo.task_category,
                wo.duration_ms,
                wo.diff_lines_added,
                wo.diff_lines_removed,
                wo.tool_errors,
                wo.quality_score,
                wo.audit_report,
                wo.verified_patch_sha256,
                wo.failure_category.map(|c| c.as_str()),
                wo.created_at,
                wo.started_at,
                wo.finished_at
            ],
        )?;
        Self::upsert_known_checkout_conn(&tx, &wo.repo_path, None)?;
        tx.commit()?;
        Ok(())
    }

    fn insert_known_checkout_alias_conn(
        conn: &rusqlite::Connection,
        raw_norm: &str,
        alias: &str,
    ) -> rusqlite::Result<()> {
        let a = alias.trim();
        if raw_norm.is_empty()
            || a.is_empty()
            || a.eq_ignore_ascii_case("global")
            || a.contains('/')
            || a.contains('\\')
        {
            return Ok(());
        }
        conn.execute(
            "INSERT OR IGNORE INTO known_checkout_aliases (raw_norm, alias) VALUES (?1, ?2)",
            params![raw_norm, a],
        )?;
        Ok(())
    }

    /// H36-01 + H37-01 + M36-07 + M37-03: Durably and FAIL-CLOSED records an observed checkout
    /// directory in `known_checkouts` + `known_checkout_aliases`:
    /// - When a subdirectory (e.g. `/P/C/src`) sits inside an independent Git root (`/P/C`),
    ///   ALSO persists `/P/C` itself with `had_own_git_root = 1` so descendant-only registrations
    ///   NEVER lose their historical checkout root if `/P/C/.git` disappears!
    /// - Preserves historical `checkout_canon_key` monotonically (never overwrites with a collapsed
    ///   ancestor key when `excluded.had_own_git_root = 0`)!
    /// - Appends ALL historical display/basename aliases into `known_checkout_aliases` without
    ///   overwriting prior aliases!
    /// - Propagates SQLite errors to the enclosing transaction!
    fn upsert_known_checkout_conn(
        conn: &rusqlite::Connection,
        repo_path: &str,
        display_name: Option<&str>,
    ) -> rusqlite::Result<()> {
        let p = std::path::Path::new(repo_path);
        if repo_path.trim().is_empty() || !p.is_absolute() {
            return Ok(());
        }
        let raw_norm = crate::config::normalize_raw_dir_identity(repo_path);
        if raw_norm.is_empty() {
            return Ok(());
        }
        let git_root_opt = crate::config::resolve_git_toplevel_path(p);
        let root_norm_opt = git_root_opt
            .as_ref()
            .map(|r| crate::config::normalize_raw_dir_identity(&r.to_string_lossy()));
        let is_own_git_root = root_norm_opt.as_deref() == Some(raw_norm.as_str());
        let now_iso = Utc::now().to_rfc3339();

        // H37-01-A: If observing a subdirectory of an independent Git checkout (e.g. `/P/C/src`
        // inside `/P/C`), durably record the authoritative Git root `/P/C` with `had_own_git_root=1`!
        if let (Some(git_root), Some(root_norm)) = (git_root_opt.as_ref(), root_norm_opt.as_ref()) {
            if !is_own_git_root && !root_norm.is_empty() {
                let root_str = git_root.to_string_lossy().into_owned();
                let root_ck = crate::config::canonical_repo_key(&root_str);
                if !root_ck.is_empty() {
                    conn.execute(
                        "INSERT INTO known_checkouts (raw_norm, repo_path, display_name, had_own_git_root, had_own_git_root_source, checkout_canon_key, updated_at)
                         VALUES (?1, ?2, NULL, 1, 'live_git', ?3, ?4)
                         ON CONFLICT(raw_norm) DO UPDATE SET
                             repo_path = excluded.repo_path,
                             had_own_git_root = 1,
                             had_own_git_root_source = 'live_git',
                             checkout_canon_key = excluded.checkout_canon_key,
                             updated_at = excluded.updated_at",
                        params![root_norm, root_str, root_ck, now_iso],
                    )?;
                    if let Some(fname) = git_root.file_name().and_then(|s| s.to_str()) {
                        Self::insert_known_checkout_alias_conn(conn, root_norm, fname)?;
                    }
                    if let Some(dn) = display_name.map(str::trim).filter(|s| !s.is_empty()) {
                        Self::insert_known_checkout_alias_conn(conn, root_norm, dn)?;
                    }
                }
            }
        }

        let had_own: i64 = if is_own_git_root { 1 } else { 0 };
        let own_source: &str = if is_own_git_root { "live_git" } else { "none" };
        let canon_key = match git_root_opt.as_ref() {
            Some(r) => crate::config::canonical_repo_key(&r.to_string_lossy()),
            None => crate::config::canonical_repo_key(repo_path),
        };
        if canon_key.is_empty() {
            return Ok(());
        }
        let clean_display = display_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        conn.execute(
            "INSERT INTO known_checkouts (raw_norm, repo_path, display_name, had_own_git_root, had_own_git_root_source, checkout_canon_key, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(raw_norm) DO UPDATE SET
                 repo_path = CASE
                     WHEN known_checkouts.had_own_git_root = 1 AND excluded.had_own_git_root = 0 THEN known_checkouts.repo_path
                     ELSE excluded.repo_path
                 END,
                 display_name = COALESCE(known_checkouts.display_name, excluded.display_name),
                 had_own_git_root = MAX(known_checkouts.had_own_git_root, excluded.had_own_git_root),
                 had_own_git_root_source = CASE
                     WHEN excluded.had_own_git_root = 1 THEN 'live_git'
                     ELSE known_checkouts.had_own_git_root_source
                 END,
                 checkout_canon_key = CASE
                     WHEN known_checkouts.checkout_canon_key != '' AND excluded.had_own_git_root = 0 THEN known_checkouts.checkout_canon_key
                     ELSE excluded.checkout_canon_key
                 END,
                 updated_at = excluded.updated_at",
            params![raw_norm, repo_path, clean_display, had_own, own_source, canon_key, now_iso],
        )?;
        // H37-01-B: Persist ALL historical display/basename aliases append-only for checkout roots!
        if is_own_git_root || raw_norm == canon_key {
            if let Some(ref dn) = clean_display {
                Self::insert_known_checkout_alias_conn(conn, &raw_norm, dn)?;
            }
            if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
                Self::insert_known_checkout_alias_conn(conn, &raw_norm, fname)?;
            }
        }
        Ok(())
    }

    pub fn record_known_checkout(&self, repo_path: &str, display_name: Option<&str>) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        Self::upsert_known_checkout_conn(&tx, repo_path, display_name)?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_known_checkouts(&self) -> Result<Vec<KnownCheckoutRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut alias_map: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        {
            let mut astmt =
                conn.prepare("SELECT raw_norm, alias FROM known_checkout_aliases ORDER BY alias ASC")?;
            let arows = astmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for pair in arows {
                let (rn, al) = pair?;
                alias_map.entry(rn).or_default().push(al);
            }
        }
        let mut stmt = conn.prepare(
            "SELECT raw_norm, repo_path, display_name, COALESCE(had_own_git_root, 0), checkout_canon_key
             FROM known_checkouts
             ORDER BY had_own_git_root DESC, updated_at DESC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let raw_norm: String = r.get(0)?;
                let display_name: Option<String> = r.get(2)?;
                let had_i: i64 = r.get(3).unwrap_or(0);
                let mut aliases = alias_map.remove(&raw_norm).unwrap_or_default();
                if let Some(ref dn) = display_name {
                    if !aliases.iter().any(|a| a.eq_ignore_ascii_case(dn)) {
                        aliases.push(dn.clone());
                    }
                }
                Ok(KnownCheckoutRecord {
                    raw_norm,
                    repo_path: r.get(1)?,
                    display_name,
                    had_own_git_root: had_i != 0,
                    checkout_canon_key: r.get(4)?,
                    aliases,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Test-only unconditional WorkOrder fixture update; all production writers use narrow/CAS methods.
    #[cfg(test)]
    pub fn update_work_order(&self, wo: &WorkOrder) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE work_orders SET
                worktree_path = ?2, branch_name = ?3, assigned_engine = ?4, status = ?5,
                steps_taken = ?6, local_tokens_in = ?7, local_tokens_out = ?8,
                frontier_tokens_saved = ?9, verify_passed = ?10, verify_output = ?11,
                git_diff = ?12, summary = ?13, error = ?14,
                local_model = ?15, task_category = ?16, duration_ms = ?17,
                diff_lines_added = ?18, diff_lines_removed = ?19, tool_errors = ?20,
                quality_score = ?21, audit_report = ?22, verified_patch_sha256 = ?23,
                failure_category = ?24, started_at = ?25, finished_at = ?26
             WHERE id = ?1",
            params![
                wo.id,
                wo.worktree_path,
                wo.branch_name,
                wo.assigned_engine,
                wo.status,
                wo.steps_taken,
                wo.local_tokens_in,
                wo.local_tokens_out,
                wo.frontier_tokens_saved,
                wo.verify_passed.map(|b| if b { 1 } else { 0 }),
                wo.verify_output,
                wo.git_diff,
                wo.summary,
                wo.error,
                wo.local_model,
                wo.task_category,
                wo.duration_ms,
                wo.diff_lines_added,
                wo.diff_lines_removed,
                wo.tool_errors,
                wo.quality_score,
                wo.audit_report,
                wo.verified_patch_sha256,
                wo.failure_category.map(|c| c.as_str()),
                wo.started_at,
                wo.finished_at
            ],
        )?;
        Ok(())
    }

    /// Codex R26 P1 #1 + R30 P1 #4: Atomic ownership-conditioned update that modifies `work_orders`
    /// ONLY while the row is still active (`status IN ('queued', 'running')`) AND still belongs to
    /// the EXACT claimed execution `(expected_engine, expected_started_at)` — preventing a stale
    /// standalone worker from ever overwriting a reaped+escalated run!
    pub fn update_work_order_if_owned(
        &self,
        wo: &WorkOrder,
        expected_engine: &str,
        expected_started_at: Option<&str>,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE work_orders SET
                worktree_path = ?2, branch_name = ?3, assigned_engine = ?4, status = ?5,
                steps_taken = ?6, local_tokens_in = ?7, local_tokens_out = ?8,
                frontier_tokens_saved = ?9, verify_passed = ?10, verify_output = ?11,
                git_diff = ?12, summary = ?13, error = ?14,
                local_model = ?15, task_category = ?16, duration_ms = ?17,
                diff_lines_added = ?18, diff_lines_removed = ?19, tool_errors = ?20,
                quality_score = ?21, audit_report = ?22, verified_patch_sha256 = ?23,
                failure_category = ?24, started_at = ?25, finished_at = ?26
             WHERE id = ?1
               AND status IN ('queued', 'running')
               AND assigned_engine = ?27
               AND (started_at IS ?28)",
            params![
                wo.id,
                wo.worktree_path,
                wo.branch_name,
                wo.assigned_engine,
                wo.status,
                wo.steps_taken,
                wo.local_tokens_in,
                wo.local_tokens_out,
                wo.frontier_tokens_saved,
                wo.verify_passed.map(|b| if b { 1 } else { 0 }),
                wo.verify_output,
                wo.git_diff,
                wo.summary,
                wo.error,
                wo.local_model,
                wo.task_category,
                wo.duration_ms,
                wo.diff_lines_added,
                wo.diff_lines_removed,
                wo.tool_errors,
                wo.quality_score,
                wo.audit_report,
                wo.verified_patch_sha256,
                wo.failure_category.map(|c| c.as_str()),
                wo.started_at,
                wo.finished_at,
                expected_engine,
                expected_started_at
            ],
        )?;
        Ok(rows > 0)
    }

    /// Codex R50 P1 #1: Ownership-conditioned post-cleanup update of `worktree_path`/`branch_name`
    /// ONLY for the exact terminal `(id, status, assigned_engine, started_at)` execution!
    pub fn update_work_order_worktree_path_if_owned(
        &self,
        wo_id: &str,
        expected_status: &str,
        expected_engine: &str,
        expected_started_at: Option<&str>,
        worktree_path: Option<&str>,
        branch_name: Option<&str>,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE work_orders SET worktree_path = ?5, branch_name = ?6
             WHERE id = ?1
               AND status = ?2
               AND assigned_engine = ?3
               AND (started_at IS ?4)",
            params![
                wo_id,
                expected_status,
                expected_engine,
                expected_started_at,
                worktree_path,
                branch_name,
            ],
        )?;
        Ok(rows > 0)
    }

    /// Codex R30 P1 #4: Atomically claims a `queued` WorkOrder for execution (`status = 'running'`
    /// with a fresh unique nanosecond `started_at`), rejecting already-running/reaped/escalated rows.
    pub fn claim_queued_work_order_for_run(&self, wo: &WorkOrder) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE work_orders SET status = 'running', started_at = ?2
             WHERE id = ?1 AND status = 'queued' AND assigned_engine = ?3 AND started_at IS NULL",
            params![wo.id, wo.started_at, wo.assigned_engine],
        )?;
        Ok(rows > 0)
    }

    /// Codex R27 P2 #4 + R30 P1 #5: Compare-and-set failure/reaper update conditioned on BOTH the
    /// exact observed `status` AND exact `started_at` (`IS` handles SQL NULL), updating ONLY
    /// failure/terminal columns so stale snapshots can NEVER clobber concurrent runs/applies!
    pub fn reap_work_order_if_unchanged(
        &self,
        wo: &WorkOrder,
        expected_status: &str,
        expected_started_at: Option<&str>,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE work_orders SET
                status = ?2, error = ?3, failure_category = ?4, finished_at = ?5,
                verify_passed = ?6, verified_patch_sha256 = ?7
             WHERE id = ?1
               AND status = ?8
               AND (started_at IS ?9)",
            params![
                wo.id,
                wo.status,
                wo.error,
                wo.failure_category.map(|c| c.as_str()),
                wo.finished_at,
                wo.verify_passed.map(|b| if b { 1 } else { 0 }),
                wo.verified_patch_sha256,
                expected_status,
                expected_started_at,
            ],
        )?;
        Ok(rows > 0)
    }

    /// Deterministic cross-process OS lease file path scoped to this SQLite database file + `(namespace, key)`.
    pub fn named_lease_path(&self, namespace: &str, key: &str) -> std::path::PathBuf {
        use sha2::{Digest, Sha256};
        let parent = self
            .db_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        let db_name = self
            .db_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("equinox.db");
        let mut hasher = Sha256::new();
        hasher.update(namespace.as_bytes());
        hasher.update(b":");
        hasher.update(key.as_bytes());
        let hex = format!("{:x}", hasher.finalize());
        parent
            .join(format!(".{db_name}_wo_leases"))
            .join(format!("{namespace}_{}.lock", &hex[..24]))
    }

    /// Codex R31 P1 #2 + R32 P1 #4: Non-blocking cross-process + in-process exclusive lease
    /// acquisition scoped to this SQLite DB for `(namespace, key)`.
    pub fn try_acquire_named_lease(
        &self,
        namespace: &str,
        key: &str,
    ) -> Result<Option<WorkOrderExecutionLease>> {
        WorkOrderExecutionLease::try_acquire_at_path(self.named_lease_path(namespace, key))
    }

    pub fn try_acquire_work_order_lease(
        &self,
        wo_id: &str,
    ) -> Result<Option<WorkOrderExecutionLease>> {
        self.try_acquire_named_lease("wo", wo_id)
    }

    /// Codex R32 P2 #7: Synchronous cancellation-safe CAS transition for an abandoned/cancelled
    /// running execution or escalation (conditioned strictly on `(engine, started_at)`).
    pub fn fail_abandoned_running_work_order(
        &self,
        wo_id: &str,
        expected_engine: &str,
        expected_started_at: &str,
        reason: &str,
    ) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE work_orders SET
                status = 'failed',
                failure_category = 'infrastructure',
                error = ?4,
                finished_at = ?5
             WHERE id = ?1
               AND status = 'running'
               AND assigned_engine = ?2
               AND started_at = ?3",
            params![wo_id, expected_engine, expected_started_at, reason, now],
        )?;
        Ok(rows > 0)
    }

    /// Codex R31 P1 #1 + R32 P2 #8: Narrow CAS metric update for historical backfill — NEVER touches
    /// `status`, `worktree_path`, `verify_passed`, `verified_patch_sha256`, or execution timestamps,
    /// AND conditions on unchanged `quality_score` so concurrent adaptive rework penalties are NEVER erased!
    pub fn update_work_order_backfill_metrics(
        &self,
        wo: &WorkOrder,
        expected_status: &str,
        expected_engine: &str,
        expected_started_at: Option<&str>,
        expected_quality_score: i64,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE work_orders SET
                local_model = ?2, task_category = ?3, duration_ms = ?4,
                diff_lines_added = ?5, diff_lines_removed = ?6, quality_score = ?7
             WHERE id = ?1
               AND status = ?8
               AND assigned_engine = ?9
               AND (started_at IS ?10)
               AND quality_score = ?11",
            params![
                wo.id,
                wo.local_model,
                wo.task_category,
                wo.duration_ms,
                wo.diff_lines_added,
                wo.diff_lines_removed,
                wo.quality_score,
                expected_status,
                expected_engine,
                expected_started_at,
                expected_quality_score,
            ],
        )?;
        Ok(rows > 0)
    }

    /// Codex R33 P2 #8 + R34 P2 #5: Atomically claims the FIRST rework transition
    /// (`rework_detected = 0 AND first_pass_ok = 1`) and applies the work-order quality-score penalty
    /// inside ONE `BEGIN IMMEDIATE` SQLite transaction. If the backing `work_orders` row exists and
    /// is currently in an active/applying lifecycle state (`queued`/`running`/`applying*`), ROLLS
    /// BACK cleanly so the trajectory is NEVER burned without charging the penalty!
    pub fn claim_first_rework_and_penalize_work_order(
        &self,
        trj: &AdaptiveTrajectoryRow,
    ) -> Result<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing_wo_status: Option<String> = tx
            .query_row(
                "SELECT status FROM work_orders WHERE id = ?1",
                params![trj.work_order_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(ref st) = existing_wo_status {
            if matches!(
                st.as_str(),
                "queued" | "running" | "applying" | "applying_pre" | "applying_post"
            ) {
                drop(tx);
                return Ok(false);
            }
        }
        let claimed = tx.execute(
            "UPDATE adaptive_trajectory
             SET rework_detected = 1,
                 first_pass_ok = 0,
                 rework_cost_usd = ?2,
                 net_roi_usd = ?3,
                 rework_reason = ?4
             WHERE work_order_id = ?1
               AND rework_detected = 0
               AND first_pass_ok = 1",
            params![
                trj.work_order_id,
                trj.rework_cost_usd,
                trj.net_roi_usd,
                trj.rework_reason,
            ],
        )?;
        if claimed == 0 {
            drop(tx);
            return Ok(false);
        }
        if existing_wo_status.is_some() {
            // Apply single narrow quality_score penalty strictly on non-active/non-applying rows
            // and require exactly 1 affected row before committing, THEN synchronize
            // `adaptive_trajectory.quality_score` inside the SAME transaction (Codex R48 P2 #5)!
            let wo_updated = tx.execute(
                "UPDATE work_orders
                 SET quality_score = MIN(MAX(quality_score - 28, 0), 55)
                 WHERE id = ?1
                   AND status NOT IN ('queued', 'running', 'applying', 'applying_pre', 'applying_post')",
                params![trj.work_order_id],
            )?;
            if wo_updated != 1 {
                drop(tx);
                return Ok(false);
            }
            tx.execute(
                "UPDATE adaptive_trajectory
                 SET quality_score = (SELECT quality_score FROM work_orders WHERE id = ?1)
                 WHERE work_order_id = ?1",
                params![trj.work_order_id],
            )?;
        } else {
            tx.execute(
                "UPDATE adaptive_trajectory
                 SET quality_score = MIN(MAX(quality_score - 28, 0), 55)
                 WHERE work_order_id = ?1",
                params![trj.work_order_id],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Codex R31 P1 #1: Narrow CAS `quality_score` update (test helper; production rework uses
    /// transactional `claim_first_rework_and_penalize_work_order`).
    #[cfg(test)]
    pub fn update_work_order_quality_score_if_unchanged(
        &self,
        id: &str,
        quality_score: i64,
        expected_status: &str,
        expected_engine: &str,
        expected_started_at: Option<&str>,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE work_orders SET quality_score = ?2
             WHERE id = ?1
               AND status = ?3
               AND assigned_engine = ?4
               AND (started_at IS ?5)",
            params![
                id,
                quality_score,
                expected_status,
                expected_engine,
                expected_started_at,
            ],
        )?;
        Ok(rows > 0)
    }

    /// Codex R29 P1 #4 + R30 P1 #5 + R31 P2 #7: Atomically claims a non-active, non-applying,
    /// non-applied WorkOrder for frontier escalation ONLY if the row STILL matches the exact
    /// observed `(expected_status, expected_engine, expected_started_at)` snapshot!
    pub fn claim_work_order_for_escalation(
        &self,
        wo: &WorkOrder,
        expected_status: &str,
        expected_engine: &str,
        expected_started_at: Option<&str>,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE work_orders SET
                assigned_engine = ?2, status = 'running',
                verified_patch_sha256 = NULL, verify_passed = NULL,
                started_at = ?3, finished_at = NULL
             WHERE id = ?1
               AND status = ?4
               AND assigned_engine = ?5
               AND (started_at IS ?6)
               AND status NOT IN ('queued', 'running', 'applying', 'applying_pre', 'applying_post', 'applied')",
            params![
                wo.id,
                wo.assigned_engine,
                wo.started_at,
                expected_status,
                expected_engine,
                expected_started_at,
            ],
        )?;
        Ok(rows > 0)
    }

    /// Codex R30 P1 #5 + R31 P2 #8: Phase-1 cross-process atomic claim for `apply_worktree_to_repo`
    /// (`succeeded -> applying_pre`), strictly BEFORE any working-tree mutation.
    pub fn claim_work_order_for_apply(&self, wo_id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE work_orders SET status = 'applying_pre'
             WHERE id = ?1 AND status = 'succeeded' AND verify_passed = 1",
            params![wo_id],
        )?;
        Ok(rows > 0)
    }

    /// Codex R31 P2 #8: Phase-2 transition (`applying_pre -> applying_post`) persisted IMMEDIATELY
    /// BEFORE spawning `git apply` so a process crash during/after `git apply` is unambiguously
    /// distinguished from a safe pre-apply crash and NEVER blindly reapplied or permanently stranded!
    pub fn mark_work_order_applying_post(&self, wo_id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE work_orders SET status = 'applying_post'
             WHERE id = ?1 AND status = 'applying_pre'",
            params![wo_id],
        )?;
        Ok(rows > 0)
    }

    /// Restores a claimed `applying_pre` (or explicitly non-zero-rejected `applying_post`)
    /// WorkOrder back to `'succeeded'`, returning `Result<bool>` so callers NEVER silently ignore
    /// SQLite write failures (Codex R48 P2 #3)!
    pub fn release_applying_claim_to_succeeded(&self, wo_id: &str) -> Result<bool> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow!("SQLite connection mutex poisoned"))?;
        let rows = conn.execute(
            "UPDATE work_orders SET status = 'succeeded'
             WHERE id = ?1 AND status IN ('applying', 'applying_pre', 'applying_post')",
            params![wo_id],
        )?;
        Ok(rows > 0)
    }

    /// Finalizes a claimed `'applying_post'` WorkOrder to `'applied'` atomically.
    pub fn finalize_applied_work_order(&self, wo: &WorkOrder) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE work_orders SET worktree_path = ?2, status = 'applied'
             WHERE id = ?1 AND status IN ('applying_post', 'applying')",
            params![wo.id, wo.worktree_path],
        )?;
        Ok(rows > 0)
    }

    /// Codex R31 P2 #8: Reconciles an abandoned Apply phase ONLY while the caller holds the
    /// exclusive `WorkOrderExecutionLease` (proving the prior Apply owner has exited/crashed!).
    /// - `applying_pre` -> cleanly restored to `succeeded` (Git was never invoked).
    /// - `applying_post` / legacy `applying` -> explicitly transitioned to `failed` (indeterminate
    ///   post-Git state; invalidates verification certificate so patch is NEVER blindly reapplied!).
    pub fn reconcile_abandoned_apply_under_lease(
        &self,
        wo_id: &str,
        _lease: &WorkOrderExecutionLease,
    ) -> Result<Option<&'static str>> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let recovered_pre = conn.execute(
            "UPDATE work_orders SET status = 'succeeded'
             WHERE id = ?1 AND status = 'applying_pre'",
            params![wo_id],
        )?;
        if recovered_pre > 0 {
            return Ok(Some("succeeded"));
        }
        let reconciled_post = conn.execute(
            "UPDATE work_orders SET
                status = 'failed',
                failure_category = 'infrastructure',
                verify_passed = NULL,
                verified_patch_sha256 = NULL,
                error = 'Aplicação anterior foi interrompida durante/após `git apply` — verifique `git status` manualmente antes de reaplicar ou escalonar.',
                finished_at = ?2
             WHERE id = ?1 AND status IN ('applying_post', 'applying')",
            params![wo_id, now],
        )?;
        if reconciled_post > 0 {
            return Ok(Some("failed"));
        }
        Ok(None)
    }

    /// H12-05: Narrow atomic update for audit_report ONLY, conditioned on unchanged status & diff
    /// so a late audit can NEVER resurrect an invalidated verification certificate or overwrite Apply/Escalate!
    pub fn update_work_order_audit_report(
        &self,
        id: &str,
        audit_report: &str,
        expected_status: &str,
        expected_diff: Option<&str>,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE work_orders
                SET audit_report = ?2
              WHERE id = ?1
                AND status = ?3
                AND COALESCE(git_diff, '') = COALESCE(?4, '')",
            params![id, audit_report, expected_status, expected_diff],
        )?;
        Ok(rows > 0)
    }

    /// L12-05 / L13-03: Consistent offset-paginated list + total count inside an explicit SQLite read
    /// transaction so cross-connection writers cannot skew `total` vs `items`!
    pub fn list_work_orders_paged_with_total(&self, limit: usize, offset: usize) -> Result<(Vec<WorkOrder>, usize)> {
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        let total: i64 = tx.query_row("SELECT COUNT(*) FROM work_orders", [], |r| r.get(0))?;
        let out = {
            let mut stmt = tx.prepare(
                "SELECT id, title, spec, repo_path, files_hint, verify_cmd, use_worktree,
                        worktree_path, branch_name, requested_by, assigned_engine, escalate_to,
                        status, max_steps, steps_taken, local_tokens_in, local_tokens_out,
                        frontier_tokens_saved, verify_passed, verify_output, git_diff, summary, error,
                        local_model, task_category, duration_ms, diff_lines_added, diff_lines_removed,
                        tool_errors, quality_score, audit_report,
                        created_at, started_at, finished_at, verified_patch_sha256, failure_category
                 FROM work_orders ORDER BY created_at DESC, id DESC LIMIT ?1 OFFSET ?2",
            )?;
            let rows = stmt.query_map(params![limit as i64, offset as i64], map_work_order_row)?;
            let mut items = Vec::new();
            for r in rows {
                items.push(r?);
            }
            items
        };
        tx.commit()?;
        Ok((out, total.max(0) as usize))
    }

    pub fn get_work_order(&self, id: &str) -> Result<Option<WorkOrder>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, title, spec, repo_path, files_hint, verify_cmd, use_worktree,
                    worktree_path, branch_name, requested_by, assigned_engine, escalate_to,
                    status, max_steps, steps_taken, local_tokens_in, local_tokens_out,
                    frontier_tokens_saved, verify_passed, verify_output, git_diff, summary, error,
                    local_model, task_category, duration_ms, diff_lines_added, diff_lines_removed,
                    tool_errors, quality_score, audit_report,
                    created_at, started_at, finished_at, verified_patch_sha256, failure_category
             FROM work_orders WHERE id = ?1",
            params![id],
            map_work_order_row,
        )
        .optional()
        .map_err(Into::into)
    }

    /// M31-02: Returns ALL distinct non-empty work-order checkout paths independently of history
    /// row caps so colliding basenames (e.g. older `/left/App` behind 40+ newer `/right/App` rows)
    /// are ALWAYS discovered by the watchdog alias index!
    pub fn list_distinct_work_order_repo_paths(&self) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT repo_path FROM work_orders WHERE TRIM(repo_path) != ''",
        )?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_work_orders(&self, limit: usize) -> Result<Vec<WorkOrder>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, spec, repo_path, files_hint, verify_cmd, use_worktree,
                    worktree_path, branch_name, requested_by, assigned_engine, escalate_to,
                    status, max_steps, steps_taken, local_tokens_in, local_tokens_out,
                    frontier_tokens_saved, verify_passed, verify_output, git_diff, summary, error,
                    local_model, task_category, duration_ms, diff_lines_added, diff_lines_removed,
                    tool_errors, quality_score, audit_report,
                    created_at, started_at, finished_at, verified_patch_sha256, failure_category
             FROM work_orders ORDER BY created_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], map_work_order_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_work_orders_since(&self, since_iso: &str, limit: usize) -> Result<Vec<WorkOrder>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, spec, repo_path, files_hint, verify_cmd, use_worktree,
                    worktree_path, branch_name, requested_by, assigned_engine, escalate_to,
                    status, max_steps, steps_taken, local_tokens_in, local_tokens_out,
                    frontier_tokens_saved, verify_passed, verify_output, git_diff, summary, error,
                    local_model, task_category, duration_ms, diff_lines_added, diff_lines_removed,
                    tool_errors, quality_score, audit_report,
                    created_at, started_at, finished_at, verified_patch_sha256, failure_category
             FROM work_orders WHERE created_at >= ?1 ORDER BY created_at DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![since_iso, limit as i64], map_work_order_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn add_work_order_step(
        &self,
        work_order_id: &str,
        step_no: i64,
        actor: &str,
        tool_name: Option<&str>,
        input_summary: &str,
        output_summary: &str,
        duration_ms: i64,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO work_order_steps (work_order_id, step_no, actor, tool_name, input_summary, output_summary, duration_ms, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                work_order_id,
                step_no,
                actor,
                tool_name,
                input_summary,
                output_summary,
                duration_ms,
                now
            ],
        )?;
        Ok(())
    }

    pub fn list_work_order_steps(&self, work_order_id: &str) -> Result<Vec<WorkOrderStep>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, work_order_id, step_no, actor, tool_name, input_summary, output_summary, duration_ms, created_at
             FROM work_order_steps WHERE work_order_id = ?1 ORDER BY step_no ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![work_order_id], |r| {
            Ok(WorkOrderStep {
                id: r.get(0)?,
                work_order_id: r.get(1)?,
                step_no: r.get(2)?,
                actor: r.get(3)?,
                tool_name: r.get(4)?,
                input_summary: r.get(5)?,
                output_summary: r.get(6)?,
                duration_ms: r.get(7)?,
                created_at: r.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ---------- SCHEDULED TASKS ----------

    pub fn upsert_task(&self, task: &ScheduledTask) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO scheduled_tasks (
                id, name, description, source, source_path, tier, provider, escalate_provider,
                schedule, rrule_raw, enabled, notify_policy, command, prompt, repo_path,
                last_run_at, last_status, created_at, updated_at
            ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)
            ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                description = excluded.description,
                tier = excluded.tier,
                provider = excluded.provider,
                escalate_provider = excluded.escalate_provider,
                schedule = excluded.schedule,
                enabled = excluded.enabled,
                notify_policy = excluded.notify_policy,
                command = excluded.command,
                prompt = excluded.prompt,
                repo_path = excluded.repo_path,
                updated_at = excluded.updated_at",
            params![
                task.id,
                task.name,
                task.description,
                task.source,
                task.source_path,
                task.tier,
                task.provider,
                task.escalate_provider,
                task.schedule,
                task.rrule_raw,
                if task.enabled { 1 } else { 0 },
                task.notify_policy,
                task.command,
                task.prompt,
                task.repo_path,
                task.last_run_at,
                task.last_status,
                task.created_at,
                task.updated_at
            ],
        )?;
        Ok(())
    }

    /// Non-destructive upsert for external Claude/Codex automation imports:
    /// - Inserts new routines (paused by default so Equinox never double-fires alongside Claude/Codex).
    /// - Preserves user customizations (`enabled`, `name`, `tier`, `provider`, `escalate_provider`,
    ///   `notify_policy`, `prompt`, `command`, and any non-manual `schedule`) on re-import,
    ///   while opportunistically backfilling missing `source_path`/`rrule_raw`/`repo_path` or
    ///   upgrading a placeholder `'manual'` schedule when real cron metadata is discovered.
    /// Returns `Ok(true)` if newly inserted, `Ok(false)` if already present.
    pub fn upsert_imported_task(&self, task: &ScheduledTask) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let existing: Option<(String, Option<String>, Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT schedule, repo_path, source_path, rrule_raw FROM scheduled_tasks WHERE id = ?1",
                params![task.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;

        if let Some((cur_schedule, cur_repo, cur_source_path, cur_rrule)) = existing {
            let new_schedule = if cur_schedule.trim() == "manual" && task.schedule.trim() != "manual" {
                task.schedule.as_str()
            } else {
                cur_schedule.as_str()
            };
            let cur_repo_missing = cur_repo
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none();
            let new_repo = if cur_repo_missing {
                task.repo_path.as_deref()
            } else {
                cur_repo.as_deref()
            };
            let new_source_path = task.source_path.as_deref().or(cur_source_path.as_deref());
            let new_rrule = task.rrule_raw.as_deref().or(cur_rrule.as_deref());

            let changed = new_schedule != cur_schedule
                || new_repo != cur_repo.as_deref()
                || new_source_path != cur_source_path.as_deref()
                || new_rrule != cur_rrule.as_deref();
            if changed {
                conn.execute(
                    "UPDATE scheduled_tasks
                     SET schedule = ?1,
                         repo_path = ?2,
                         source_path = ?3,
                         rrule_raw = ?4,
                         updated_at = ?5
                     WHERE id = ?6",
                    params![
                        new_schedule,
                        new_repo,
                        new_source_path,
                        new_rrule,
                        task.updated_at,
                        task.id
                    ],
                )?;
            }
            return Ok(false);
        }

        conn.execute(
            "INSERT INTO scheduled_tasks (
                id, name, description, source, source_path, tier, provider, escalate_provider,
                schedule, rrule_raw, enabled, notify_policy, command, prompt, repo_path,
                last_run_at, last_status, created_at, updated_at
            ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
            params![
                task.id,
                task.name,
                task.description,
                task.source,
                task.source_path,
                task.tier,
                task.provider,
                task.escalate_provider,
                task.schedule,
                task.rrule_raw,
                if task.enabled { 1 } else { 0 },
                task.notify_policy,
                task.command,
                task.prompt,
                task.repo_path,
                task.last_run_at,
                task.last_status,
                task.created_at,
                task.updated_at
            ],
        )?;
        Ok(true)
    }

    /// Atomically claims a `(task_id, minute_key)` scheduled slot in SQLite so daemon restarts
    /// or overlapping ticks NEVER fire the same cron routine twice in the same minute, and never
    /// overlap while a previous run for this task is still `'running'`.
    pub fn try_claim_scheduled_minute(
        &self,
        task_id: &str,
        minute_key: &str,
        utc_minute_prefix: &str,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute(
            "UPDATE scheduled_tasks
             SET last_scheduled_minute = ?1
             WHERE id = ?2
               AND enabled = 1
               AND (last_scheduled_minute IS NULL OR last_scheduled_minute <> ?1)
               AND NOT EXISTS (
                   SELECT 1 FROM task_runs
                   WHERE task_id = ?2
                     AND (
                         status = 'running'
                         OR substr(started_at, 1, 16) = ?3
                     )
               )",
            params![minute_key, task_id, utc_minute_prefix],
        )?;
        Ok(n > 0)
    }

    pub fn list_tasks(&self) -> Result<Vec<ScheduledTask>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, description, source, source_path, tier, provider, escalate_provider,
                    schedule, rrule_raw, enabled, notify_policy, command, prompt, repo_path,
                    last_run_at, last_status, created_at, updated_at
             FROM scheduled_tasks ORDER BY enabled DESC, updated_at DESC",
        )?;
        let rows = stmt.query_map([], map_task_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_task(&self, id: &str) -> Result<Option<ScheduledTask>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, name, description, source, source_path, tier, provider, escalate_provider,
                    schedule, rrule_raw, enabled, notify_policy, command, prompt, repo_path,
                    last_run_at, last_status, created_at, updated_at
             FROM scheduled_tasks WHERE id = ?1",
            params![id],
            map_task_row,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn set_task_enabled(&self, id: &str, enabled: bool) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let n = conn.execute(
            "UPDATE scheduled_tasks SET enabled = ?1, updated_at = ?2 WHERE id = ?3",
            params![if enabled { 1 } else { 0 }, now, id],
        )?;
        Ok(n > 0)
    }

    pub fn update_task_tier(
        &self,
        id: &str,
        tier: &str,
        provider: &str,
        escalate_provider: Option<&str>,
    ) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let n = conn.execute(
            "UPDATE scheduled_tasks SET tier = ?1, provider = ?2, escalate_provider = ?3, updated_at = ?4 WHERE id = ?5",
            params![tier, provider, escalate_provider, now, id],
        )?;
        Ok(n > 0)
    }

    pub fn update_task_details(
        &self,
        id: &str,
        name: &str,
        schedule: &str,
        notify_policy: &str,
        tier: &str,
        provider: &str,
        escalate_provider: Option<Option<&str>>,
        command: Option<&str>,
        prompt: Option<&str>,
        repo_path: Option<&str>,
    ) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let (update_escalate, escalate_val) = match escalate_provider {
            Some(opt) => (1i64, opt),
            None => (0i64, None),
        };
        // R2-P2-09: Atomic single-statement conditional update so omitted `escalate_provider`
        // preserves concurrent edits without a separate read-modify-write race!
        let n = conn.execute(
            "UPDATE scheduled_tasks SET
                name = ?1, schedule = ?2, notify_policy = ?3, tier = ?4, provider = ?5,
                escalate_provider = CASE WHEN ?6 = 1 THEN ?7 ELSE escalate_provider END,
                command = ?8, prompt = ?9, repo_path = ?10, updated_at = ?11,
                last_scheduled_minute = CASE WHEN schedule <> ?2 THEN NULL ELSE last_scheduled_minute END
             WHERE id = ?12",
            params![
                name,
                schedule,
                notify_policy,
                tier,
                provider,
                update_escalate,
                escalate_val,
                command,
                prompt,
                repo_path,
                now,
                id
            ],
        )?;
        Ok(n > 0)
    }

    pub fn delete_task(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute("DELETE FROM scheduled_tasks WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    pub fn mark_task_run_result(&self, task_id: &str, status: &str, at: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE scheduled_tasks SET last_run_at = ?1, last_status = ?2, updated_at = ?1 WHERE id = ?3",
            params![at, status, task_id],
        )?;
        Ok(())
    }

    pub fn insert_task_run(&self, run: &TaskRun) -> Result<()> {
        self.insert_task_run_with_pid(run, Some(std::process::id() as i64))
    }

    pub fn insert_task_run_with_pid(&self, run: &TaskRun, owner_pid: Option<i64>) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO task_runs (id, task_id, tier_used, provider_used, status, escalated, silent, output, local_tokens, frontier_tokens_saved, duration_ms, started_at, finished_at, owner_pid)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            params![
                run.id,
                run.task_id,
                run.tier_used,
                run.provider_used,
                run.status,
                if run.escalated { 1 } else { 0 },
                if run.silent { 1 } else { 0 },
                run.output,
                run.local_tokens,
                run.frontier_tokens_saved,
                run.duration_ms,
                run.started_at,
                run.finished_at,
                owner_pid
            ],
        )?;
        Ok(())
    }

    /// Reaps `task_runs` orphaned in `'running'` state after a daemon crash or restart.
    /// Uses `owner_pid` liveness checks (ensuring the PID still belongs to an Equinox binary)
    /// so live runs triggered by a sibling `equinox mcp` process are never mistakenly reaped.
    pub fn reap_orphaned_task_runs(&self) -> Result<usize> {
        let candidates: Vec<(String, String, String, String, Option<i64>)> = {
            let conn = self.conn.lock().unwrap();
            let mut stmt = conn.prepare(
                "SELECT id, task_id, started_at, output, owner_pid
                 FROM task_runs
                 WHERE status = 'running'",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?
                .filter_map(|r| r.ok())
                .collect();
            rows
        };
        if candidates.is_empty() {
            return Ok(0);
        }

        let current_pid = std::process::id();
        let now_dt = Utc::now();
        let now = now_dt.to_rfc3339();
        let mut sys = sysinfo::System::new();
        let mut reaped = 0usize;

        for (run_id, task_id, started_at, output, owner_pid) in candidates {
            let is_orphan = match owner_pid.and_then(|p| u32::try_from(p).ok()) {
                Some(pid) if pid == current_pid => false,
                Some(pid) => {
                    let spid = sysinfo::Pid::from_u32(pid);
                    sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[spid]), true);
                    match sys.process(spid) {
                        None => true,
                        Some(proc_info) => {
                            let pname = proc_info.name().to_string_lossy().to_ascii_lowercase();
                            !pname.contains("equinox")
                        }
                    }
                }
                None => {
                    // Legacy row without owner_pid: only reap once older than 180s.
                    chrono::DateTime::parse_from_rfc3339(&started_at)
                        .map(|dt| (now_dt - dt.with_timezone(&Utc)).num_seconds() >= 180)
                        .unwrap_or(true)
                }
            };
            if !is_orphan {
                continue;
            }

            let new_output = if output.trim().is_empty() {
                "Equinox daemon foi reiniciado durante a execução desta rotina.".to_string()
            } else {
                format!(
                    "{}\n\n[interrompido: Equinox daemon foi reiniciado durante a execução]",
                    output.trim_end()
                )
            };

            let conn = self.conn.lock().unwrap();
            let updated = conn.execute(
                "UPDATE task_runs
                 SET status = 'failed',
                     output = ?1,
                     finished_at = ?2
                 WHERE id = ?3 AND status = 'running'",
                params![new_output, now, run_id],
            )?;
            if updated > 0 {
                reaped += 1;
                // Sync task's `last_status` only if no newer run exists for this task.
                let latest_run_id: Option<String> = conn
                    .query_row(
                        "SELECT id FROM task_runs WHERE task_id = ?1 ORDER BY started_at DESC, id DESC LIMIT 1",
                        params![task_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                if latest_run_id.as_deref() == Some(run_id.as_str()) {
                    let _ = conn.execute(
                        "UPDATE scheduled_tasks SET last_run_at = ?1, last_status = 'failed', updated_at = ?1 WHERE id = ?2",
                        params![now, task_id],
                    );
                }
            }
        }
        Ok(reaped)
    }

    pub fn update_task_run(&self, run: &TaskRun) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE task_runs SET tier_used = ?2, provider_used = ?3, status = ?4, escalated = ?5,
                silent = ?6, output = ?7, local_tokens = ?8, frontier_tokens_saved = ?9,
                duration_ms = ?10, finished_at = ?11
             WHERE id = ?1",
            params![
                run.id,
                run.tier_used,
                run.provider_used,
                run.status,
                if run.escalated { 1 } else { 0 },
                if run.silent { 1 } else { 0 },
                run.output,
                run.local_tokens,
                run.frontier_tokens_saved,
                run.duration_ms,
                run.finished_at
            ],
        )?;
        Ok(())
    }

    pub fn list_task_runs(&self, task_id: Option<&str>, limit: usize) -> Result<Vec<TaskRun>> {
        let conn = self.conn.lock().unwrap();
        let sql = if task_id.is_some() {
            "SELECT id, task_id, tier_used, provider_used, status, escalated, silent, output, local_tokens, frontier_tokens_saved, duration_ms, started_at, finished_at
             FROM task_runs WHERE task_id = ?1 ORDER BY started_at DESC LIMIT ?2"
        } else {
            "SELECT id, task_id, tier_used, provider_used, status, escalated, silent, output, local_tokens, frontier_tokens_saved, duration_ms, started_at, finished_at
             FROM task_runs ORDER BY started_at DESC LIMIT ?1"
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = if let Some(tid) = task_id {
            stmt.query_map(params![tid, limit as i64], map_task_run_row)?
        } else {
            stmt.query_map(params![limit as i64], map_task_run_row)?
        };
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// P2-10: Returns the latest `limit` global runs PLUS guarantees the latest run per task
    /// is always included so a busy routine can never evict another routine's latest failure.
    pub fn list_task_runs_for_overview(&self, limit: usize) -> Result<Vec<TaskRun>> {
        let conn = self.conn.lock().unwrap();
        let sql = "
            SELECT id, task_id, tier_used, provider_used, status, escalated, silent, output, local_tokens, frontier_tokens_saved, duration_ms, started_at, finished_at
            FROM (
                SELECT *, ROW_NUMBER() OVER (PARTITION BY task_id ORDER BY started_at DESC, id DESC) AS rn
                FROM task_runs
            )
            WHERE rn = 1
               OR id IN (SELECT id FROM task_runs ORDER BY started_at DESC, id DESC LIMIT ?1)
            ORDER BY started_at DESC, id DESC
        ";
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(params![limit as i64], map_task_run_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn insert_chat_message(
        &self,
        role: &str,
        mode_requested: &str,
        provider_used: &str,
        route_reason: &str,
        content: &str,
        local_tokens: i64,
        frontier_tokens_saved: i64,
    ) -> Result<ChatMessage> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO chat_messages (role, mode_requested, provider_used, route_reason, content, local_tokens, frontier_tokens_saved, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                role,
                mode_requested,
                provider_used,
                route_reason,
                content,
                local_tokens,
                frontier_tokens_saved,
                now
            ],
        )?;
        let id = conn.last_insert_rowid();
        Ok(ChatMessage {
            id,
            role: role.to_string(),
            mode_requested: mode_requested.to_string(),
            provider_used: provider_used.to_string(),
            route_reason: route_reason.to_string(),
            content: content.to_string(),
            local_tokens,
            frontier_tokens_saved,
            created_at: now,
        })
    }

    pub fn list_chat_messages(&self, limit: usize) -> Result<Vec<ChatMessage>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, role, mode_requested, provider_used, route_reason, content, local_tokens, frontier_tokens_saved, created_at
             FROM chat_messages ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(ChatMessage {
                id: r.get(0)?,
                role: r.get(1)?,
                mode_requested: r.get(2)?,
                provider_used: r.get(3)?,
                route_reason: r.get(4)?,
                content: r.get(5)?,
                local_tokens: r.get(6)?,
                frontier_tokens_saved: r.get(7)?,
                created_at: r.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        out.reverse();
        Ok(out)
    }

    pub fn clear_chat_messages(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM chat_messages", [])?;
        Ok(())
    }

    pub fn upsert_project_memory(&self, scope: &str, title: &str, content: &str, tags: Vec<String>) -> Result<MemoryItem> {
        let now = Utc::now().to_rfc3339();
        let tags_json = serde_json::to_string(&tags)?;
        let existing_id: Option<String> = {
            let conn = self.conn.lock().unwrap();
            conn.query_row(
                "SELECT id FROM memories WHERE kind = 'project' AND scope = ?1 LIMIT 1",
                params![scope],
                |r| r.get(0),
            )
            .optional()?
        };
        if let Some(id) = existing_id {
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "UPDATE memories SET title = ?1, content = ?2, tags = ?3, updated_at = ?4 WHERE id = ?5",
                params![title, content, tags_json, now, id],
            )?;
            Ok(MemoryItem {
                id,
                kind: "project".into(),
                scope: scope.into(),
                repo_key: String::new(),
                title: title.into(),
                content: content.into(),
                source_provider: "equinox".into(),
                tags,
                pinned: false,
                created_at: now.clone(),
                updated_at: now,
            })
        } else {
            self.insert_memory(NewMemory {
                kind: "project".into(),
                scope: scope.into(),
                title: title.into(),
                content: content.into(),
                source_provider: "equinox".into(),
                tags,
                pinned: false,
            })
        }
    }

    // ---------- EVENTS & TELEMETRY ----------

    pub fn log_event(
        &self,
        kind: &str,
        provider: &str,
        title: &str,
        detail: &str,
        tokens_local: i64,
        tokens_saved: i64,
    ) -> Result<TransitEvent> {
        self.log_event_with_wo(kind, provider, title, detail, tokens_local, tokens_saved, None)
    }

    pub fn log_event_with_wo(
        &self,
        kind: &str,
        provider: &str,
        title: &str,
        detail: &str,
        tokens_local: i64,
        tokens_saved: i64,
        work_order_id: Option<&str>,
    ) -> Result<TransitEvent> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO events (kind, provider, title, detail, tokens_local, tokens_saved, work_order_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![kind, provider, title, detail, tokens_local, tokens_saved, work_order_id, now],
        )?;
        let id = conn.last_insert_rowid();
        Ok(TransitEvent {
            id,
            kind: kind.to_string(),
            provider: provider.to_string(),
            title: title.to_string(),
            detail: detail.to_string(),
            tokens_local,
            tokens_saved,
            created_at: now,
        })
    }

    pub fn list_events(&self, limit: usize) -> Result<Vec<TransitEvent>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, kind, provider, title, detail, tokens_local, tokens_saved, created_at
             FROM events ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            let kind: String = r.get(1)?;
            let title: String = r.get(3)?;
            let raw_saved: i64 = r.get(6)?;
            // Historical failed offload events must NEVER surface legacy estimated tokens as realized savings!
            let tokens_saved = if kind == "offload" && title.to_ascii_lowercase().contains("(failed)") {
                0
            } else {
                raw_saved
            };
            Ok(TransitEvent {
                id: r.get(0)?,
                kind,
                provider: r.get(2)?,
                title,
                detail: r.get(4)?,
                tokens_local: r.get(5)?,
                tokens_saved,
                created_at: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn meridian_stats(&self) -> Result<MeridianStats> {
        let conn = self.conn.lock().unwrap();
        let (total_wo, local_ok, escalated, wo_local_tok, wo_saved_tok): (i64, i64, i64, i64, i64) =
            conn.query_row(
                "SELECT
                    COUNT(*),
                    COALESCE(SUM(CASE WHEN assigned_engine = 'local' AND status IN ('succeeded', 'applied') AND verify_passed = 1 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN status = 'escalated' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(local_tokens_in + local_tokens_out), 0),
                    COALESCE(SUM(CASE WHEN status IN ('succeeded', 'applied') AND verify_passed = 1 THEN frontier_tokens_saved ELSE 0 END), 0)
                 FROM work_orders",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?;
        // Note: `task_runs` schema has no `applied`/`verify_passed` columns — `status = 'succeeded'` is its exact verified completion state.
        let (total_runs, t0_t1, t2_t3, run_local_tok, run_saved_tok): (i64, i64, i64, i64, i64) =
            conn.query_row(
                "SELECT
                    COUNT(*),
                    COALESCE(SUM(CASE WHEN tier_used IN ('t0_script', 't1_local') AND escalated = 0 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN tier_used IN ('t2_hybrid', 't3_frontier') OR escalated = 1 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(local_tokens), 0),
                    COALESCE(SUM(CASE WHEN status = 'succeeded' THEN frontier_tokens_saved ELSE 0 END), 0)
                 FROM task_runs",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?;
        let memory_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))?;
        let active_tasks: i64 = conn.query_row(
            "SELECT COUNT(*) FROM scheduled_tasks WHERE enabled = 1",
            [],
            |r| r.get(0),
        )?;

        let total_units = total_wo + total_runs;
        let local_units = local_ok + t0_t1;
        let ratio = if total_units > 0 {
            (local_units as f64) / (total_units as f64)
        } else {
            1.0
        };

        Ok(MeridianStats {
            total_work_orders: total_wo,
            local_succeeded: local_ok,
            escalated_count: escalated,
            total_task_runs: total_runs,
            t0_t1_runs: t0_t1,
            t2_t3_runs: t2_t3,
            local_tokens_used: wo_local_tok + run_local_tok,
            frontier_tokens_saved: wo_saved_tok + run_saved_tok,
            memory_count,
            active_tasks,
            local_offload_ratio: (ratio * 1000.0).round() / 1000.0,
        })
    }

    pub fn provider_savings_since(&self, since_iso: &str) -> Result<Vec<ProviderSavingsRow>> {
        let conn = self.conn.lock().unwrap();
        let mut map: std::collections::HashMap<String, ProviderSavingsRow> =
            std::collections::HashMap::new();

        let normalize = |raw: &str| -> String {
            let low = raw.trim().to_ascii_lowercase();
            if low.contains("claude") {
                "claude".to_string()
            } else if low.contains("codex") || low.contains("openai") {
                "codex".to_string()
            } else if low.contains("gemini") || low.contains("antigravity") {
                "gemini".to_string()
            } else if low.contains("local") || low.contains("qwen") || low.contains("ollama") {
                "local".to_string()
            } else {
                "equinox".to_string()
            }
        };

        fn ensure_row<'a>(
            map: &'a mut std::collections::HashMap<String, ProviderSavingsRow>,
            prov: &str,
        ) -> &'a mut ProviderSavingsRow {
            map.entry(prov.to_string())
                .or_insert_with(|| ProviderSavingsRow {
                    provider: prov.to_string(),
                    work_orders_offloaded: 0,
                    mcp_context_calls: 0,
                    local_tokens_used: 0,
                    tokens_saved: 0,
                })
        }

        for p in ["claude", "codex", "gemini", "local"] {
            ensure_row(&mut map, p);
        }

        // 1. Work Orders (authoritative rule: ONLY positively verified `verify_passed = 1` succeeded/applied jobs earn realized savings!)
        {
            let mut stmt = conn.prepare(
                "SELECT requested_by, local_tokens_in + local_tokens_out,
                        CASE WHEN status IN ('succeeded', 'applied') AND verify_passed = 1 THEN frontier_tokens_saved ELSE 0 END,
                        CASE WHEN status IN ('succeeded', 'applied') AND verify_passed = 1 THEN 1 ELSE 0 END
                 FROM work_orders
                 WHERE created_at >= ?1",
            )?;
            let rows = stmt.query_map([since_iso], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            for row in rows.flatten() {
                let req_by = normalize(&row.0);
                let local_tok = row.1.max(0);
                let saved = row.2.max(0);
                let ok_cnt = row.3.max(0);
                if matches!(req_by.as_str(), "claude" | "codex" | "gemini") {
                    let entry = ensure_row(&mut map, &req_by);
                    entry.work_orders_offloaded += ok_cnt;
                    entry.tokens_saved += saved;
                }
                let loc = ensure_row(&mut map, "local");
                loc.local_tokens_used += local_tok;
                if !matches!(req_by.as_str(), "claude" | "codex" | "gemini") {
                    loc.tokens_saved += saved;
                }
            }
        }

        // 2. MCP context digest calls (tokens saved via cross-provider context reuse)
        {
            let mut stmt = conn.prepare(
                "SELECT provider, COUNT(*), COALESCE(SUM(tokens_saved), 0)
                 FROM events
                 WHERE kind = 'mcp_call' AND created_at >= ?1
                 GROUP BY provider",
            )?;
            let rows = stmt.query_map([since_iso], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows.flatten() {
                let p = normalize(&row.0);
                if matches!(p.as_str(), "claude" | "codex" | "gemini") {
                    let entry = ensure_row(&mut map, &p);
                    entry.mcp_context_calls += row.1;
                    entry.tokens_saved += row.2.max(0);
                }
            }
        }

        // 3. Hub Chat + Scheduled Task Runs run on local GPU
        {
            let (chat_local, chat_saved): (i64, i64) = conn.query_row(
                "SELECT COALESCE(SUM(local_tokens), 0), COALESCE(SUM(frontier_tokens_saved), 0)
                 FROM chat_messages
                 WHERE role = 'assistant' AND created_at >= ?1",
                [since_iso],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            // `task_runs` schema has no `applied`/`verify_passed` columns; `status = 'succeeded'` is its exact verified state.
            let (run_local, run_saved): (i64, i64) = conn.query_row(
                "SELECT COALESCE(SUM(local_tokens), 0),
                        COALESCE(SUM(CASE WHEN status = 'succeeded' THEN frontier_tokens_saved ELSE 0 END), 0)
                 FROM task_runs
                 WHERE started_at >= ?1",
                [since_iso],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let loc = ensure_row(&mut map, "local");
            loc.local_tokens_used += chat_local.max(0) + run_local.max(0);
            loc.tokens_saved += chat_saved.max(0) + run_saved.max(0);
        }

        let mut out: Vec<ProviderSavingsRow> = map.into_values().collect();
        out.sort_by(|a, b| a.provider.cmp(&b.provider));
        Ok(out)
    }

    // ---------- SESSION HANDOFFS (PASSAGEM DE BASTÃO) ----------

    pub fn insert_session_handoff(&self, h: NewSessionHandoff) -> Result<SessionHandoff> {
        let now = Utc::now().to_rfc3339();
        let id = format!("hnd_{}", &Uuid::new_v4().simple().to_string()[..10]);
        let files_json = serde_json::to_string(&h.touched_files)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO session_handoffs (
                id, source_provider, source_session_id, target_provider, project, repo_path,
                worktree_path, git_branch, git_head, title, objective, completed_summary,
                pending_next_steps, touched_files, git_diff_stat, resume_prompt, status,
                claimed_by, created_at, updated_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, 'ready', NULL, ?17, ?18
             )",
            params![
                id,
                h.source_provider,
                h.source_session_id,
                h.target_provider,
                h.project,
                h.repo_path,
                h.worktree_path,
                h.git_branch,
                h.git_head,
                h.title,
                h.objective,
                h.completed_summary,
                h.pending_next_steps,
                files_json,
                h.git_diff_stat,
                h.resume_prompt,
                now,
                now
            ],
        )?;
        Ok(SessionHandoff {
            id,
            source_provider: h.source_provider,
            source_session_id: h.source_session_id,
            target_provider: h.target_provider,
            project: h.project,
            repo_path: h.repo_path,
            worktree_path: h.worktree_path,
            git_branch: h.git_branch,
            git_head: h.git_head,
            title: h.title,
            objective: h.objective,
            completed_summary: h.completed_summary,
            pending_next_steps: h.pending_next_steps,
            touched_files: h.touched_files,
            git_diff_stat: h.git_diff_stat,
            resume_prompt: h.resume_prompt,
            status: "ready".to_string(),
            claimed_by: None,
            created_at: now.clone(),
            updated_at: now,
        })
    }

    pub fn get_session_handoff(&self, id: &str) -> Result<Option<SessionHandoff>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, source_provider, source_session_id, target_provider, project, repo_path,
                    worktree_path, git_branch, git_head, title, objective, completed_summary,
                    pending_next_steps, touched_files, git_diff_stat, resume_prompt, status,
                    claimed_by, created_at, updated_at
             FROM session_handoffs WHERE id = ?1",
        )?;
        let mut rows = stmt.query([id])?;
        if let Some(r) = rows.next()? {
            Ok(Some(map_handoff_row(r)?))
        } else {
            Ok(None)
        }
    }

    pub fn list_session_handoffs(
        &self,
        project: Option<&str>,
        status: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SessionHandoff>> {
        let conn = self.conn.lock().unwrap();
        let mut sql = String::from(
            "SELECT id, source_provider, source_session_id, target_provider, project, repo_path,
                    worktree_path, git_branch, git_head, title, objective, completed_summary,
                    pending_next_steps, touched_files, git_diff_stat, resume_prompt, status,
                    claimed_by, created_at, updated_at
             FROM session_handoffs WHERE 1=1",
        );
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(p) = project.filter(|s| !s.trim().is_empty() && *s != "global") {
            sql.push_str(" AND LOWER(project) = LOWER(?)");
            vals.push(rusqlite::types::Value::from(p.to_string()));
        }
        if let Some(st) = status.filter(|s| !s.trim().is_empty()) {
            sql.push_str(" AND status = ?");
            vals.push(rusqlite::types::Value::from(st.to_string()));
        }
        sql.push_str(" ORDER BY created_at DESC LIMIT ?");
        vals.push(rusqlite::types::Value::from(limit as i64));

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(vals.iter()), map_handoff_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn claim_session_handoff(&self, id: &str, claimed_by: &str) -> Result<Option<SessionHandoff>> {
        let now = Utc::now().to_rfc3339();
        {
            let conn = self.conn.lock().unwrap();
            let changed = conn.execute(
                "UPDATE session_handoffs
                 SET status = 'claimed', claimed_by = ?1, updated_at = ?2
                 WHERE id = ?3",
                params![claimed_by, now, id],
            )?;
            if changed == 0 {
                return Ok(None);
            }
        }
        self.get_session_handoff(id)
    }

    pub fn complete_session_handoff(&self, id: &str) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE session_handoffs SET status = 'completed', updated_at = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        Ok(changed > 0)
    }

    pub fn delete_session_handoff(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute("DELETE FROM session_handoffs WHERE id = ?1", [id])?;
        Ok(changed > 0)
    }

    pub fn count_ready_handoffs(&self) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM session_handoffs WHERE status = 'ready'",
            [],
            |r| r.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    /// Called on daemon startup to clean up genuinely orphaned Work Orders left stuck in
    /// `running`/`queued` or abandoned Apply phases by a previous crashed process — strictly skipping
    /// any WorkOrder whose cross-process `WorkOrderExecutionLease` is actively held by a live
    /// standalone MCP/CLI worker AND preserving brand-new `queued` rows (<15s old) still racing
    /// executor startup (Codex R31 P1 #2 + P2 #8 + R32 P2 #5)!
    pub fn reap_orphaned_work_orders(&self) -> Result<usize> {
        let candidates: Vec<(String, String, String, Option<String>, String)> = {
            let conn = self.conn.lock().unwrap();
            let mut stmt = conn.prepare(
                "SELECT id, status, assigned_engine, started_at, created_at
                 FROM work_orders
                 WHERE status IN ('running', 'queued', 'applying', 'applying_pre', 'applying_post')",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?
                .filter_map(|r| r.ok())
                .collect();
            rows
        };

        let now_dt = Utc::now();
        let now = now_dt.to_rfc3339();
        let mut changed = 0usize;
        for (id, status, engine, started_at, created_at) in candidates {
            // Codex R32 P2 #5: Never reap a freshly enqueued `queued` row (<15s old) inserted by a
            // sibling MCP/CLI process moments before its spawned executor acquires the OS lease!
            if status == "queued" {
                let age_secs = chrono::DateTime::parse_from_rfc3339(&created_at)
                    .map(|dt| (now_dt - dt.with_timezone(&Utc)).num_seconds())
                    .unwrap_or(0);
                if age_secs < 15 {
                    continue;
                }
            }
            // Acquire the cross-process OS lease BEFORE mutating the row: if a live standalone
            // worker or active Apply holds the lease (or probing fails), skip fail-safe!
            let Some(_lease) = self.try_acquire_work_order_lease(&id).ok().flatten() else {
                continue;
            };
            let conn = self.conn.lock().unwrap();
            let rows = match status.as_str() {
                "running" | "queued" => conn.execute(
                    "UPDATE work_orders
                     SET status = 'failed',
                         failure_category = COALESCE(failure_category, 'infrastructure'),
                         error = COALESCE(error, 'Equinox daemon foi reiniciado enquanto este Work Order aguardava — reenvie ou continue direto.'),
                         finished_at = ?1
                     WHERE id = ?2
                       AND status = ?3
                       AND assigned_engine = ?4
                       AND (started_at IS ?5)",
                    params![now, id, status, engine, started_at],
                )?,
                "applying_pre" => conn.execute(
                    "UPDATE work_orders
                     SET status = 'succeeded'
                     WHERE id = ?1
                       AND status = 'applying_pre'
                       AND assigned_engine = ?2
                       AND (started_at IS ?3)",
                    params![id, engine, started_at],
                )?,
                "applying_post" | "applying" => conn.execute(
                    "UPDATE work_orders
                     SET status = 'failed',
                         failure_category = 'infrastructure',
                         verify_passed = NULL,
                         verified_patch_sha256 = NULL,
                         error = 'Aplicação anterior foi interrompida durante/após `git apply` — verifique `git status` manualmente antes de reaplicar ou escalonar.',
                         finished_at = ?1
                     WHERE id = ?2
                       AND status = ?3
                       AND assigned_engine = ?4
                       AND (started_at IS ?5)",
                    params![now, id, status, engine, started_at],
                )?,
                _ => 0,
            };
            changed += rows;
        }
        Ok(changed)
    }

    /// Clears `worktree_path` on succeeded isolated work orders whose BOTH `repo_path` and
    /// `worktree_path` no longer exist on disk so Studio never leaves ghost "Ready to apply" badges,
    /// while PRESERVING `use_worktree = 1` as immutable execution provenance (Codex R42 P2)!
    pub fn clear_orphaned_scratch_worktrees(&self) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, repo_path, worktree_path
             FROM work_orders
             WHERE status = 'succeeded' AND use_worktree = 1 AND worktree_path IS NOT NULL",
        )?;
        let rows: Vec<(String, String, Option<String>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .filter_map(|x| x.ok())
            .collect();
        drop(stmt);

        let mut cleared = 0usize;
        for (id, repo_path, wt_path) in rows {
            let repo_exists = std::path::Path::new(&repo_path).exists();
            let wt_exists = wt_path
                .as_deref()
                .map(|p| !p.trim().is_empty() && std::path::Path::new(p).exists())
                .unwrap_or(false);
            if !repo_exists && !wt_exists {
                cleared += conn.execute(
                    "UPDATE work_orders SET worktree_path = NULL WHERE id = ?1",
                    [id],
                )?;
            }
        }
        Ok(cleared)
    }

    /// Anti-deadlock check for PreToolUse hooks: returns true if a local Work Order
    /// failed within `window_secs` on the same repository or targeting any of `target_paths`.
    pub fn has_recent_failed_work_order(
        &self,
        cwd: Option<&str>,
        target_paths: &[String],
        window_secs: i64,
    ) -> Result<bool> {
        let cutoff = (Utc::now() - chrono::Duration::seconds(window_secs)).to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT repo_path, files_hint, spec FROM work_orders
             WHERE status = 'failed' AND COALESCE(finished_at, created_at) >= ?1
             ORDER BY created_at DESC LIMIT 20",
        )?;
        let rows = stmt.query_map([cutoff], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;

        let norm = |s: &str| s.replace('\\', "/").trim_end_matches('/').to_ascii_lowercase();
        let cwd_norm = cwd.map(norm);
        let targets_norm: Vec<String> = target_paths.iter().map(|p| norm(p)).collect();
        let basenames: Vec<String> = targets_norm
            .iter()
            .filter_map(|p| p.rsplit('/').next().map(|b| b.to_string()))
            .filter(|b| b.len() >= 4)
            .collect();

        for row in rows {
            let (repo_path, files_hint, spec) = row?;
            let repo_norm = norm(&repo_path);
            if !repo_norm.is_empty() {
                if let Some(ref c) = cwd_norm {
                    if c == &repo_norm || c.starts_with(&format!("{repo_norm}/")) || repo_norm.starts_with(&format!("{c}/")) {
                        return Ok(true);
                    }
                }
                if targets_norm
                    .iter()
                    .any(|t| t.starts_with(&format!("{repo_norm}/")) || t == &repo_norm)
                {
                    return Ok(true);
                }
            }
            let files_lower = files_hint.to_ascii_lowercase();
            let spec_lower = spec.to_ascii_lowercase();
            if basenames
                .iter()
                .any(|b| files_lower.contains(b) || spec_lower.contains(b))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Counts currently active (`queued` or `running`) local GPU Work Orders created within
    /// the last 4 minutes, used by PreToolUse hooks to avoid stacking jobs onto a busy GPU.
    pub fn count_active_local_work_orders(&self) -> Result<usize> {
        let cutoff = (Utc::now() - chrono::Duration::seconds(240)).to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM work_orders
             WHERE assigned_engine = 'local'
               AND status IN ('queued', 'running')
               AND created_at >= ?1",
            [cutoff],
            |r| r.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    // ---------- SESSION FACETS CACHE ----------

    pub fn get_cached_session_facet(
        &self,
        provider: &str,
        session_id: &str,
        mtime_secs: i64,
    ) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT payload_json FROM session_facets_cache
             WHERE provider = ?1 AND session_id = ?2 AND mtime_secs = ?3",
            params![provider, session_id, mtime_secs],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn upsert_cached_session_facet(
        &self,
        provider: &str,
        session_id: &str,
        mtime_secs: i64,
        payload_json: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO session_facets_cache (provider, session_id, mtime_secs, payload_json)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(provider, session_id) DO UPDATE SET
               mtime_secs = excluded.mtime_secs,
               payload_json = excluded.payload_json",
            params![provider, session_id, mtime_secs, payload_json],
        )?;
        Ok(())
    }

    /// Reads cached `SessionFacet` JSON rows updated since `since_mtime_secs` directly from SQLite
    /// without scanning raw session logs on disk (O(1)ms & hermetic for telemetry rollups).
    pub fn list_recent_cached_session_facets(
        &self,
        since_mtime_secs: i64,
        limit: usize,
    ) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT payload_json FROM session_facets_cache
             WHERE mtime_secs >= ?1
             ORDER BY mtime_secs DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![since_mtime_secs, limit.clamp(1, 2000) as i64], |r| {
            r.get::<_, String>(0)
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ---------- INSIGHT REPORTS ----------

    pub fn insert_insight_report(&self, row: &InsightReportRow) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO insight_reports (
                id, window_days, generated_by_model, trigger_source, headline, payload_json, html_path, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                row.id,
                row.window_days,
                row.generated_by_model,
                row.trigger_source,
                row.headline,
                row.payload_json,
                row.html_path,
                row.created_at
            ],
        )?;
        Ok(())
    }

    pub fn list_insight_reports(&self, limit: usize) -> Result<Vec<InsightReportRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, window_days, generated_by_model, trigger_source, headline, payload_json, html_path, created_at
             FROM insight_reports ORDER BY created_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], |r| {
            Ok(InsightReportRow {
                id: r.get(0)?,
                window_days: r.get(1)?,
                generated_by_model: r.get(2)?,
                trigger_source: r.get(3)?,
                headline: r.get(4)?,
                payload_json: r.get(5)?,
                html_path: r.get(6)?,
                created_at: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_insight_report(&self, id: &str) -> Result<Option<InsightReportRow>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, window_days, generated_by_model, trigger_source, headline, payload_json, html_path, created_at
             FROM insight_reports WHERE id = ?1",
            [id],
            |r| {
                Ok(InsightReportRow {
                    id: r.get(0)?,
                    window_days: r.get(1)?,
                    generated_by_model: r.get(2)?,
                    trigger_source: r.get(3)?,
                    headline: r.get(4)?,
                    payload_json: r.get(5)?,
                    html_path: r.get(6)?,
                    created_at: r.get(7)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn latest_insight_report(&self) -> Result<Option<InsightReportRow>> {
        Ok(self.list_insight_reports(1)?.into_iter().next())
    }

    pub fn last_work_order_activity_iso(&self) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT MAX(COALESCE(finished_at, started_at, created_at)) FROM work_orders",
            [],
            |r| r.get::<_, Option<String>>(0),
        )
        .map_err(Into::into)
    }

    // ---------- SSOT RULES (Single Source of Truth across Claude / Codex / Gemini) ----------

    pub fn list_ssot_rules(&self) -> Result<Vec<SsotRule>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, content, scope, enabled, source, created_at, updated_at
             FROM ssot_rules ORDER BY enabled DESC, updated_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(SsotRule {
                id: r.get(0)?,
                title: r.get(1)?,
                content: r.get(2)?,
                scope: r.get(3)?,
                enabled: r.get::<_, i64>(4)? != 0,
                source: r.get(5)?,
                created_at: r.get(6)?,
                updated_at: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn insert_ssot_rule(
        &self,
        title: &str,
        content: &str,
        scope: &str,
        source: &str,
    ) -> Result<SsotRule> {
        let now = Utc::now().to_rfc3339();
        let id = format!("rule_{}", &Uuid::new_v4().simple().to_string()[..10]);
        let scope_clean = if scope.trim().is_empty() {
            "global".to_string()
        } else {
            scope.trim().to_string()
        };
        let rule = SsotRule {
            id,
            title: title.trim().to_string(),
            content: content.trim().to_string(),
            scope: scope_clean,
            enabled: true,
            source: source.trim().to_string(),
            created_at: now.clone(),
            updated_at: now,
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO ssot_rules (id, title, content, scope, enabled, source, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7)",
            params![
                rule.id,
                rule.title,
                rule.content,
                rule.scope,
                rule.source,
                rule.created_at,
                rule.updated_at
            ],
        )?;
        Ok(rule)
    }

    pub fn toggle_ssot_rule(&self, id: &str, enabled: bool) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE ssot_rules SET enabled = ?1, updated_at = ?2 WHERE id = ?3",
            params![if enabled { 1 } else { 0 }, now, id],
        )?;
        Ok(changed > 0)
    }

    pub fn delete_ssot_rule(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute("DELETE FROM ssot_rules WHERE id = ?1", [id])?;
        Ok(changed > 0)
    }

    // ---------- v3.0: META-MCP GATEWAY ----------

    pub fn upsert_mcp_gateway_server(&self, s: &McpGatewayServer) -> Result<()> {
        let args_json = serde_json::to_string(&s.args)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO mcp_gateway_servers (
                id, name, source_provider, transport, command, args_json, env_json, url, headers_json,
                enabled, absorbed, tool_count, est_tokens_saved, last_indexed_at, created_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)
             ON CONFLICT(id) DO UPDATE SET
                transport=excluded.transport, command=excluded.command, args_json=excluded.args_json,
                env_json=excluded.env_json, url=excluded.url, headers_json=excluded.headers_json,
                enabled=excluded.enabled, absorbed=excluded.absorbed, tool_count=excluded.tool_count,
                est_tokens_saved=excluded.est_tokens_saved, last_indexed_at=excluded.last_indexed_at",
            params![
                s.id,
                s.name,
                s.source_provider,
                s.transport,
                s.command,
                args_json,
                s.env_json,
                s.url,
                s.headers_json,
                if s.enabled { 1 } else { 0 },
                if s.absorbed { 1 } else { 0 },
                s.tool_count,
                s.est_tokens_saved,
                s.last_indexed_at,
                s.created_at
            ],
        )?;
        Ok(())
    }

    pub fn list_mcp_gateway_servers(&self) -> Result<Vec<McpGatewayServer>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, source_provider, transport, command, args_json, env_json, url, headers_json,
                    enabled, absorbed, tool_count, est_tokens_saved, last_indexed_at, created_at
             FROM mcp_gateway_servers ORDER BY absorbed DESC, source_provider ASC, name ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let args_raw: String = r.get(5)?;
            Ok(McpGatewayServer {
                id: r.get(0)?,
                name: r.get(1)?,
                source_provider: r.get(2)?,
                transport: r.get(3)?,
                command: r.get(4)?,
                args: serde_json::from_str(&args_raw).unwrap_or_default(),
                env_json: r.get(6)?,
                url: r.get(7)?,
                headers_json: r.get(8)?,
                enabled: r.get::<_, i64>(9)? != 0,
                absorbed: r.get::<_, i64>(10)? != 0,
                tool_count: r.get(11)?,
                est_tokens_saved: r.get(12)?,
                last_indexed_at: r.get(13)?,
                created_at: r.get(14)?,
            })
        })?;
        Ok(rows.filter_map(|x| x.ok()).collect())
    }

    pub fn replace_mcp_gateway_tools(&self, server_id: &str, tools: &[McpGatewayTool]) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM mcp_gateway_tools WHERE server_id = ?1", params![server_id])?;
        for t in tools {
            conn.execute(
                "INSERT INTO mcp_gateway_tools (server_id, server_name, tool_name, description, input_schema_json, updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6)",
                params![t.server_id, t.server_name, t.tool_name, t.description, t.input_schema_json, t.updated_at],
            )?;
        }
        Ok(())
    }

    pub fn search_mcp_gateway_tools(
        &self,
        query: &str,
        server_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<McpGatewayTool>> {
        let q = query.trim().to_ascii_lowercase();
        let sf = server_filter.map(|s| s.trim().to_ascii_lowercase());
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT t.server_id, t.server_name, t.tool_name, t.description, t.input_schema_json, t.updated_at
             FROM mcp_gateway_tools t
             JOIN mcp_gateway_servers s ON s.id = t.server_id
             WHERE s.enabled = 1
             ORDER BY t.server_name ASC, t.tool_name ASC",
        )?;
        let all: Vec<McpGatewayTool> = stmt
            .query_map([], |r| {
                Ok(McpGatewayTool {
                    server_id: r.get(0)?,
                    server_name: r.get(1)?,
                    tool_name: r.get(2)?,
                    description: r.get(3)?,
                    input_schema_json: r.get(4)?,
                    updated_at: r.get(5)?,
                })
            })?
            .filter_map(|x| x.ok())
            .collect();

        let terms: Vec<&str> = q.split_whitespace().filter(|w| !w.is_empty()).collect();
        let mut scored: Vec<(i32, McpGatewayTool)> = all
            .into_iter()
            .filter_map(|t| {
                if let Some(ref sname) = sf {
                    if !sname.is_empty() && !t.server_name.to_ascii_lowercase().contains(sname) {
                        return None;
                    }
                }
                if terms.is_empty() {
                    return Some((1, t));
                }
                let hay = format!(
                    "{} {} {}",
                    t.server_name.to_ascii_lowercase(),
                    t.tool_name.to_ascii_lowercase(),
                    t.description.to_ascii_lowercase()
                );
                let mut score = 0i32;
                for term in &terms {
                    if t.tool_name.to_ascii_lowercase().contains(term) {
                        score += 5;
                    } else if t.server_name.to_ascii_lowercase().contains(term) {
                        score += 3;
                    } else if hay.contains(term) {
                        score += 1;
                    }
                }
                if score > 0 { Some((score, t)) } else { None }
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.tool_name.cmp(&b.1.tool_name)));
        Ok(scored.into_iter().take(limit).map(|(_, t)| t).collect())
    }

    pub fn get_mcp_gateway_tool(&self, server_name: &str, tool_name: &str) -> Result<Option<McpGatewayTool>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT server_id, server_name, tool_name, description, input_schema_json, updated_at
             FROM mcp_gateway_tools
             WHERE lower(server_name) = lower(?1) AND lower(tool_name) = lower(?2)
             LIMIT 1",
        )?;
        let res = stmt
            .query_row(params![server_name, tool_name], |r| {
                Ok(McpGatewayTool {
                    server_id: r.get(0)?,
                    server_name: r.get(1)?,
                    tool_name: r.get(2)?,
                    description: r.get(3)?,
                    input_schema_json: r.get(4)?,
                    updated_at: r.get(5)?,
                })
            })
            .optional()?;
        Ok(res)
    }

    // ---------- v3.0: KAIZEN PDCA EXPERIMENTS & AUTORESEARCH ----------

    pub fn insert_kaizen_experiment(&self, exp: &KaizenExperiment) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO kaizen_experiments (
                id, title, kind, hypothesis, action_payload_json, linked_rule_id, status,
                baseline_avg_tokens, baseline_quality, baseline_friction,
                current_avg_tokens, current_quality, current_friction,
                delta_tokens_pct, delta_quality, verdict_note, started_at, evaluated_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
            params![
                exp.id,
                exp.title,
                exp.kind,
                exp.hypothesis,
                exp.action_payload_json,
                exp.linked_rule_id,
                exp.status,
                exp.baseline_avg_tokens,
                exp.baseline_quality,
                exp.baseline_friction,
                exp.current_avg_tokens,
                exp.current_quality,
                exp.current_friction,
                exp.delta_tokens_pct,
                exp.delta_quality,
                exp.verdict_note,
                exp.started_at,
                exp.evaluated_at
            ],
        )?;
        Ok(())
    }

    pub fn update_kaizen_experiment(&self, exp: &KaizenExperiment) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE kaizen_experiments SET
                status=?2, current_avg_tokens=?3, current_quality=?4, current_friction=?5,
                delta_tokens_pct=?6, delta_quality=?7, verdict_note=?8, evaluated_at=?9
             WHERE id=?1",
            params![
                exp.id,
                exp.status,
                exp.current_avg_tokens,
                exp.current_quality,
                exp.current_friction,
                exp.delta_tokens_pct,
                exp.delta_quality,
                exp.verdict_note,
                exp.evaluated_at
            ],
        )?;
        Ok(())
    }

    pub fn list_kaizen_experiments(&self, limit: usize) -> Result<Vec<KaizenExperiment>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, kind, hypothesis, action_payload_json, linked_rule_id, status,
                    baseline_avg_tokens, baseline_quality, baseline_friction,
                    current_avg_tokens, current_quality, current_friction,
                    delta_tokens_pct, delta_quality, verdict_note, started_at, evaluated_at
             FROM kaizen_experiments ORDER BY started_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(KaizenExperiment {
                id: r.get(0)?,
                title: r.get(1)?,
                kind: r.get(2)?,
                hypothesis: r.get(3)?,
                action_payload_json: r.get(4)?,
                linked_rule_id: r.get(5)?,
                status: r.get(6)?,
                baseline_avg_tokens: r.get(7)?,
                baseline_quality: r.get(8)?,
                baseline_friction: r.get(9)?,
                current_avg_tokens: r.get(10)?,
                current_quality: r.get(11)?,
                current_friction: r.get(12)?,
                delta_tokens_pct: r.get(13)?,
                delta_quality: r.get(14)?,
                verdict_note: r.get(15)?,
                started_at: r.get(16)?,
                evaluated_at: r.get(17)?,
            })
        })?;
        Ok(rows.filter_map(|x| x.ok()).collect())
    }

    pub fn get_kaizen_experiment(&self, id: &str) -> Result<Option<KaizenExperiment>> {
        let all = self.list_kaizen_experiments(200)?;
        Ok(all.into_iter().find(|e| e.id == id))
    }

    pub fn insert_autoresearch_run(&self, row: &AutoResearchRunRow) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO autoresearch_runs (id, trigger_source, models_tested_json, tasks_count, winner_model, results_json, summary_pt, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                row.id,
                row.trigger_source,
                row.models_tested_json,
                row.tasks_count,
                row.winner_model,
                row.results_json,
                row.summary_pt,
                row.created_at
            ],
        )?;
        Ok(())
    }

    pub fn list_autoresearch_runs(&self, limit: usize) -> Result<Vec<AutoResearchRunRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, trigger_source, models_tested_json, tasks_count, winner_model, results_json, summary_pt, created_at
             FROM autoresearch_runs ORDER BY created_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(AutoResearchRunRow {
                id: r.get(0)?,
                trigger_source: r.get(1)?,
                models_tested_json: r.get(2)?,
                tasks_count: r.get(3)?,
                winner_model: r.get(4)?,
                results_json: r.get(5)?,
                summary_pt: r.get(6)?,
                created_at: r.get(7)?,
            })
        })?;
        Ok(rows.filter_map(|x| x.ok()).collect())
    }

    // ---------- v3.0: FILE LEASES, AGENT INBOX & MISSION DAG ----------

    pub fn prune_expired_leases(&self) -> Result<usize> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("DELETE FROM agent_file_leases WHERE expires_at <= ?1", params![now])?)
    }

    pub fn list_active_leases(&self, repo_filter: Option<&str>) -> Result<Vec<AgentFileLease>> {
        // L42-01: Propagate lease-pruning SQL failures instead of silently discarding them!
        self.prune_expired_leases()?;
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, repo_path, file_pattern, is_literal, holder_provider, holder_session, reason, expires_at, created_at
             FROM agent_file_leases ORDER BY created_at DESC",
        )?;
        let rf = repo_filter.map(|s| s.replace('\\', "/").to_ascii_lowercase());
        let all_rows = stmt
            .query_map([], |r| {
                Ok(AgentFileLease {
                    id: r.get(0)?,
                    repo_path: r.get(1)?,
                    file_pattern: r.get(2)?,
                    is_literal: r.get::<_, i64>(3)? != 0,
                    holder_provider: r.get(4)?,
                    holder_session: r.get(5)?,
                    reason: r.get(6)?,
                    expires_at: r.get(7)?,
                    created_at: r.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let rows = all_rows
            .into_iter()
            .filter(|l| {
                rf.as_ref()
                    .map(|f| l.repo_path.replace('\\', "/").to_ascii_lowercase().contains(f))
                    .unwrap_or(true)
            })
            .collect();
        Ok(rows)
    }

    /// Atomically checks active leases and inserts non-conflicting leases inside a single SQLite
    /// `BEGIN IMMEDIATE` transaction so concurrent callers can NEVER both acquire overlapping leases!
    pub fn acquire_file_leases_atomic<F>(
        &self,
        candidates: Vec<AgentFileLease>,
        is_conflict: F,
    ) -> Result<(Vec<AgentFileLease>, Vec<(AgentFileLease, AgentFileLease)>)>
    where
        F: Fn(&AgentFileLease, &AgentFileLease) -> bool,
    {
        let now = Utc::now().to_rfc3339();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let _ = tx.execute("DELETE FROM agent_file_leases WHERE expires_at <= ?1", params![now]);
        let mut existing: Vec<AgentFileLease> = {
            let mut stmt = tx.prepare(
                "SELECT id, repo_path, file_pattern, is_literal, holder_provider, holder_session, reason, expires_at, created_at
                 FROM agent_file_leases
                 WHERE expires_at > ?1
                 ORDER BY created_at DESC",
            )?;
            let rows = stmt.query_map(params![now], |r| {
                Ok(AgentFileLease {
                    id: r.get(0)?,
                    repo_path: r.get(1)?,
                    file_pattern: r.get(2)?,
                    is_literal: r.get::<_, i64>(3).unwrap_or(0) != 0,
                    holder_provider: r.get(4)?,
                    holder_session: r.get(5)?,
                    reason: r.get(6)?,
                    expires_at: r.get(7)?,
                    created_at: r.get(8)?,
                })
            })?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };

        let mut acquired = Vec::new();
        let mut conflicts = Vec::new();
        for cand in candidates {
            if let Some(c) = existing.iter().find(|l| is_conflict(l, &cand)) {
                conflicts.push((cand, c.clone()));
                continue;
            }
            tx.execute(
                "INSERT INTO agent_file_leases (id, repo_path, file_pattern, is_literal, holder_provider, holder_session, reason, expires_at, created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    cand.id,
                    cand.repo_path,
                    cand.file_pattern,
                    if cand.is_literal { 1i64 } else { 0i64 },
                    cand.holder_provider,
                    cand.holder_session,
                    cand.reason,
                    cand.expires_at,
                    cand.created_at
                ],
            )?;
            existing.push(cand.clone());
            acquired.push(cand);
        }
        for l in &acquired {
            Self::upsert_known_checkout_conn(&tx, &l.repo_path, None)?;
        }
        tx.commit()?;
        Ok((acquired, conflicts))
    }

    #[allow(dead_code)]
    pub fn insert_file_lease(&self, lease: &AgentFileLease) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO agent_file_leases (id, repo_path, file_pattern, is_literal, holder_provider, holder_session, reason, expires_at, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                lease.id,
                lease.repo_path,
                lease.file_pattern,
                if lease.is_literal { 1i64 } else { 0i64 },
                lease.holder_provider,
                lease.holder_session,
                lease.reason,
                lease.expires_at,
                lease.created_at
            ],
        )?;
        Self::upsert_known_checkout_conn(&tx, &lease.repo_path, None)?;
        tx.commit()?;
        Ok(())
    }

    pub fn delete_file_lease(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("DELETE FROM agent_file_leases WHERE id = ?1", params![id])? > 0)
    }

    /// M38-04: Captures `(checkout_canon_key, checkout_requires_git)` atomically from ONE
    /// `snapshot_checkout_identity_strict` observation. Returns `None` for missing or malformed-Git
    /// paths so corrupt `.git` metadata is NEVER downgraded to confirmed non-Git!
    fn snapshot_checkout_identity_strict_db(path_raw: &str) -> Option<(String, i64)> {
        crate::config::snapshot_checkout_identity_strict(path_raw)
            .ok()
            .map(|(ck, is_git)| (ck, if is_git { 1 } else { 0 }))
    }

    /// Fallback snapshot strictly for legacy test fixtures using non-existent paths on `insert_spawned_session`.
    #[cfg(test)]
    fn snapshot_checkout_identity_lenient(path_raw: &str) -> std::result::Result<(String, i64), String> {
        let p = std::path::Path::new(path_raw);
        match crate::config::inspect_git_checkout_state(p) {
            crate::config::GitCheckoutState::MalformedGit => Err(format!(
                "Metadados `.git` corrompidos ou worktree invalidado em `{path_raw}`."
            )),
            crate::config::GitCheckoutState::Missing => {
                Ok((crate::config::canonical_repo_key(path_raw), 0))
            }
            crate::config::GitCheckoutState::ValidGitRoot(_)
            | crate::config::GitCheckoutState::ConfirmedNonGit => {
                crate::config::snapshot_checkout_identity_strict(path_raw)
                    .map(|(ck, is_git)| (ck, if is_git { 1 } else { 0 }))
            }
        }
    }

    pub fn insert_agent_message(&self, msg: &AgentMessage) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let outcome_str = msg.session_outcome.map(|o| o.as_str());
        // H39-03 + CL-L39-05 + H31-01: Distinguish:
        // - `resolved`: strict checkout snapshot succeeded at ingestion
        // - `pending_missing`: path did NOT exist on disk at ingestion (retryable ONLY if that
        //   exact directory later reappears as a valid checkout with zero ancestor collapse!)
        // - `unresolved_invalid`: path existed with malformed/corrupt `.git`, worktree error, or
        //   non-directory file — PERMANENTLY toxic, NEVER falls back to an ancestor!
        // - `alias`: non-path human alias
        let (msg_ck, msg_rg, msg_checkout_state): (Option<String>, Option<i64>, &'static str) =
            if msg.project.contains('/') || msg.project.contains('\\') {
                match Self::snapshot_checkout_identity_strict_db(&msg.project) {
                    Some((ck, rg)) => (Some(ck), Some(rg), "resolved"),
                    None if !std::path::Path::new(&msg.project).exists() => {
                        (None, None, "pending_missing")
                    }
                    None => (None, None, "unresolved_invalid"),
                }
            } else {
                (None, None, "alias")
            };
        let created_at_ns = parse_rfc3339_utc_nanos(&msg.created_at);
        conn.execute(
            "INSERT INTO agent_messages (
                id, from_provider, to_provider, project, subject, body, thread_id,
                kind, session_outcome, status, created_at, checkout_canon_key,
                checkout_requires_git, checkout_state, created_at_ns, execution_verified
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,0)",
            params![
                msg.id,
                msg.from_provider,
                msg.to_provider,
                msg.project,
                msg.subject,
                msg.body,
                msg.thread_id,
                msg.kind.as_str(),
                outcome_str,
                msg.status,
                msg.created_at,
                msg_ck,
                msg_rg,
                msg_checkout_state,
                created_at_ns
            ],
        )?;
        Ok(())
    }

    fn row_to_agent_message(r: &rusqlite::Row<'_>) -> rusqlite::Result<AgentMessage> {
        let raw_kind: String = r.get(7)?;
        let raw_outcome: Option<String> = r.get(8)?;
        Ok(AgentMessage {
            id: r.get(0)?,
            from_provider: r.get(1)?,
            to_provider: r.get(2)?,
            project: r.get(3)?,
            subject: r.get(4)?,
            body: r.get(5)?,
            thread_id: r.get(6)?,
            kind: AgentMessageKind::parse(&raw_kind),
            session_outcome: raw_outcome.as_deref().and_then(AgentMessageOutcome::parse),
            status: r.get(9)?,
            created_at: r.get(10)?,
        })
    }

    /// C2-L01: Paginated unread/all inbox query so callers filtering by repository identity can scan
    /// past >128 unrelated messages without burying older relevant directives!
    pub fn list_agent_messages_paged(
        &self,
        to_provider: Option<&str>,
        unread_only: bool,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<AgentMessage>> {
        let conn = self.conn.lock().unwrap();
        let tf = to_provider
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty() && s != "all");
        let rows: Vec<AgentMessage> = match (unread_only, tf) {
            (true, Some(target)) => {
                let mut stmt = conn.prepare(
                    "SELECT id, from_provider, to_provider, project, subject, body, thread_id, kind, session_outcome, status, created_at
                     FROM agent_messages
                     WHERE status = 'unread'
                       AND (LOWER(to_provider) = ?1 OR LOWER(to_provider) = 'all')
                     ORDER BY COALESCE(created_at_ns, 0) DESC, created_at DESC, id DESC LIMIT ?2 OFFSET ?3",
                )?;
                stmt.query_map(params![target, limit as i64, offset as i64], Self::row_to_agent_message)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
            (true, None) => {
                let mut stmt = conn.prepare(
                    "SELECT id, from_provider, to_provider, project, subject, body, thread_id, kind, session_outcome, status, created_at
                     FROM agent_messages
                     WHERE status = 'unread'
                     ORDER BY COALESCE(created_at_ns, 0) DESC, created_at DESC, id DESC LIMIT ?1 OFFSET ?2",
                )?;
                stmt.query_map(params![limit as i64, offset as i64], Self::row_to_agent_message)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
            (false, Some(target)) => {
                let mut stmt = conn.prepare(
                    "SELECT id, from_provider, to_provider, project, subject, body, thread_id, kind, session_outcome, status, created_at
                     FROM agent_messages
                     WHERE LOWER(to_provider) = ?1 OR LOWER(to_provider) = 'all'
                     ORDER BY COALESCE(created_at_ns, 0) DESC, created_at DESC, id DESC LIMIT ?2 OFFSET ?3",
                )?;
                stmt.query_map(params![target, limit as i64, offset as i64], Self::row_to_agent_message)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
            (false, None) => {
                let mut stmt = conn.prepare(
                    "SELECT id, from_provider, to_provider, project, subject, body, thread_id, kind, session_outcome, status, created_at
                     FROM agent_messages
                     ORDER BY COALESCE(created_at_ns, 0) DESC, created_at DESC, id DESC LIMIT ?1 OFFSET ?2",
                )?;
                stmt.query_map(params![limit as i64, offset as i64], Self::row_to_agent_message)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
        };
        Ok(rows)
    }

    /// C2-H02 + H-02: Detects whether ANY OTHER distinct checkout/lease/work-order/mail identity in
    /// Equinox shares the same basename as `filter_norm` — handling BOTH filesystem paths AND canonical
    /// `repo:<hash>:<basename>` keys, and failing CLOSED (`true`) if SQLite cannot verify uniqueness!
    pub fn has_distinct_repos_with_basename(
        &self,
        basename: &str,
        filter_norm: &str,
        case_insensitive: bool,
    ) -> bool {
        let base_trimmed = basename.trim();
        if base_trimmed.is_empty() || filter_norm.trim().is_empty() {
            return true;
        }
        let target_canonical_scope = crate::config::canonical_repo_scope(filter_norm);
        let Ok(conn) = self.conn.lock() else {
            return true; // fail closed
        };
        let queries = [
            "SELECT DISTINCT repo_path FROM agent_file_leases",
            "SELECT DISTINCT repo_path FROM work_orders",
            "SELECT DISTINCT repo_path FROM known_checkouts",
            "SELECT DISTINCT project FROM agent_messages WHERE project LIKE 'repo:%' OR project LIKE '%/%' OR project LIKE '%\\%' OR project LIKE '%:%'",
        ];
        for sql in queries {
            let Ok(mut stmt) = conn.prepare(sql) else {
                return true; // H-02 fail closed: cannot prove uniqueness if query fails!
            };
            let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) else {
                return true;
            };
            for row_res in rows {
                let Ok(rp) = row_res else {
                    return true;
                };
                let trimmed = rp.trim();
                if trimmed.is_empty() {
                    continue;
                }
                // H-02: Explicitly parse canonical `repo:<hash>:<basename>` scopes!
                if let Some(rest) = trimmed.strip_prefix("repo:") {
                    if trimmed == target_canonical_scope {
                        continue;
                    }
                    if let Some((_hash, canon_base)) = rest.split_once(':') {
                        let cb = canon_base.trim();
                        let same_base = if case_insensitive {
                            cb.eq_ignore_ascii_case(base_trimmed)
                        } else {
                            cb == base_trimmed
                        };
                        if same_base {
                            return true;
                        }
                    }
                    continue;
                }
                let norm = crate::config::normalize_raw_dir_identity(trimmed);
                if norm.is_empty() || norm == filter_norm {
                    continue;
                }
                let other_base = std::path::Path::new(trimmed)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .trim();
                let same_base = if case_insensitive {
                    other_base.eq_ignore_ascii_case(base_trimmed)
                } else {
                    other_base == base_trimmed
                };
                if same_base {
                    return true;
                }
            }
        }
        false
    }

    /// M31-06 + L39-01: Filters `status = 'unread'` and `to_provider` directly in SQLite BEFORE
    /// `LIMIT` and propagates row errors cleanly (zero silent `filter_map(|x| x.ok())`!).
    pub fn list_agent_messages(
        &self,
        to_provider: Option<&str>,
        unread_only: bool,
        limit: usize,
    ) -> Result<Vec<AgentMessage>> {
        self.list_agent_messages_paged(to_provider, unread_only, limit, 0)
    }

    /// M31-06 + M39-07 + CL-L38-02: Returns ALL unread messages inside the given eligibility window
    /// using strict UTC nanosecond ordering (`created_at_ns`) without swallowing row errors!
    pub fn list_unread_agent_messages_since(&self, since_iso: &str) -> Result<Vec<AgentMessage>> {
        let conn = self.conn.lock().unwrap();
        let since_ns = parse_rfc3339_utc_nanos(since_iso).unwrap_or(0);
        let mut stmt = conn.prepare(
            "SELECT id, from_provider, to_provider, project, subject, body, thread_id, kind, session_outcome, status, created_at
             FROM agent_messages
             WHERE status = 'unread'
               AND (
                   (created_at_ns IS NOT NULL AND created_at_ns >= ?1)
                   OR (created_at_ns IS NULL AND julianday(created_at) IS NOT NULL AND julianday(created_at) >= julianday(?2))
               )
             ORDER BY COALESCE(created_at_ns, 0) ASC, created_at ASC, id ASC",
        )?;
        let rows = stmt
            .query_map(params![since_ns, since_iso], Self::row_to_agent_message)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// M41-02 + M42-02: Shared SQL predicate delegating directly to the deterministic
    /// `equinox_is_synthetic_subject(subject)` scalar function (exact Rust implementation!) so
    /// SQL and Rust synthetic classification have 100% Unicode whitespace & syntax parity!
    const SQL_SWEEP_NON_SYNTHETIC_VALID: &'static str = "
        COALESCE(checkout_state, '') != 'unresolved_invalid'
        AND equinox_is_synthetic_subject(subject) = 0
    ";

    /// H38-01 + H38-03 + H39-03 + M39-07 + H41-03: Returns ALL unread messages inside the watchdog
    /// window (or freshly rearmed within the window!) WITH persisted checkout identity & `rearmed_at_ns`,
    /// excluding `'unresolved_invalid'` ingestions AND messages already tracked in `message_deliveries`!
    pub fn list_unread_agent_messages_for_watchdog(
        &self,
        since_iso: &str,
    ) -> Result<Vec<WatchdogCandidateMessage>> {
        let conn = self.conn.lock().unwrap();
        let since_ns = parse_rfc3339_utc_nanos(since_iso).unwrap_or(0);
        let mut stmt = conn.prepare(
            "SELECT m.id, m.from_provider, m.to_provider, m.project, m.subject, m.body,
                    m.thread_id, m.kind, m.session_outcome, m.status, m.created_at,
                    m.checkout_canon_key, m.checkout_requires_git, m.checkout_state,
                    m.rearmed_at_ns
             FROM agent_messages m
             WHERE m.status = 'unread'
               AND COALESCE(m.checkout_state, '') != 'unresolved_invalid'
               AND (
                   (m.rearmed_at_ns IS NOT NULL AND m.rearmed_at_ns >= ?1)
                   OR (m.created_at_ns IS NOT NULL AND m.created_at_ns >= ?1)
                   OR (m.created_at_ns IS NULL AND julianday(m.created_at) IS NOT NULL AND julianday(m.created_at) >= julianday(?2))
               )
               AND NOT EXISTS (
                   SELECT 1 FROM message_deliveries md WHERE md.msg_id = m.id
               )
             ORDER BY COALESCE(m.rearmed_at_ns, m.created_at_ns, 0) ASC, m.created_at ASC, m.id ASC",
        )?;
        let rows = stmt
            .query_map(params![since_ns, since_iso], |r| {
                let msg = Self::row_to_agent_message(r)?;
                let ck: Option<String> = r.get(11)?;
                let rg: Option<i64> = r.get(12)?;
                let cs: Option<String> = r.get(13)?;
                let rearmed_ns: Option<i64> = r.get(14)?;
                Ok(WatchdogCandidateMessage {
                    msg,
                    checkout_canon_key: ck,
                    checkout_requires_git: rg.map(|v| v != 0),
                    checkout_state: cs,
                    rearmed_at_ns: rearmed_ns,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn row_to_sweep_meta(r: &rusqlite::Row<'_>) -> rusqlite::Result<SweepMessageMeta> {
        let raw_outcome: Option<String> = r.get(7)?;
        let created_at_ns: Option<i64> = r.get(9)?;
        let ck: Option<String> = r.get(10)?;
        let rg: Option<i64> = r.get(11)?;
        let cs: Option<String> = r.get(12)?;
        let ev: i64 = r.get(13)?;
        let rearm_after_rowid: Option<i64> = r.get(14)?;
        Ok(SweepMessageMeta {
            rowid: r.get(0)?,
            id: r.get(1)?,
            from_provider: r.get(2)?,
            to_provider: r.get(3)?,
            project: r.get(4)?,
            subject: r.get(5)?,
            thread_id: r.get(6)?,
            session_outcome: raw_outcome.as_deref().and_then(AgentMessageOutcome::parse),
            created_at: r.get(8)?,
            created_at_ns,
            checkout_canon_key: ck,
            checkout_requires_git: rg.map(|v| v != 0),
            checkout_state: cs,
            execution_verified: ev != 0,
            rearm_after_rowid,
        })
    }

    /// M37-05 + H37-02 + M38-08 + M39-02 + M40-01 + M41-02: Keyset-paginated, body-free actionable
    /// unread metadata scan excluding synthetic notices (matching Rust identically!) &
    /// `'unresolved_invalid'` rows directly in SQL so unrelated rows never starve real missions!
    pub fn list_unread_for_sweep_page(
        &self,
        after_cursor: Option<(i64, &str)>,
        limit: usize,
    ) -> Result<Vec<SweepMessageMeta>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock().unwrap();
        let pred = Self::SQL_SWEEP_NON_SYNTHETIC_VALID;
        let rows = if let Some((after_ns, after_id)) = after_cursor {
            let sql = format!(
                "SELECT rowid, id, from_provider, to_provider, project, subject, thread_id,
                        session_outcome, created_at, created_at_ns,
                        checkout_canon_key, checkout_requires_git, checkout_state,
                        COALESCE(execution_verified, 0), rearm_after_rowid
                 FROM agent_messages
                 WHERE status = 'unread'
                   AND {pred}
                   AND (
                       COALESCE(created_at_ns, 0) > ?1
                       OR (COALESCE(created_at_ns, 0) = ?1 AND id > ?2)
                   )
                 ORDER BY COALESCE(created_at_ns, 0) ASC, id ASC
                 LIMIT ?3"
            );
            let mut stmt = conn.prepare(&sql)?;
            stmt.query_map(params![after_ns, after_id, limit as i64], Self::row_to_sweep_meta)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            let sql = format!(
                "SELECT rowid, id, from_provider, to_provider, project, subject, thread_id,
                        session_outcome, created_at, created_at_ns,
                        checkout_canon_key, checkout_requires_git, checkout_state,
                        COALESCE(execution_verified, 0), rearm_after_rowid
                 FROM agent_messages
                 WHERE status = 'unread'
                   AND {pred}
                 ORDER BY COALESCE(created_at_ns, 0) ASC, id ASC
                 LIMIT ?1"
            );
            let mut stmt = conn.prepare(&sql)?;
            stmt.query_map(params![limit as i64], Self::row_to_sweep_meta)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(rows)
    }

    /// M38-08 + H39-04: Returns active claimed/legacy `antigravity_queue` sessions (`dispatched_to_app`
    /// | `running` ONLY — NEVER uncollected `queued`!) so sweep only scans relevant reply pairs!
    pub fn list_active_relay_session_windows(&self) -> Result<Vec<(String, String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT target_provider, requested_by, created_at
             FROM spawned_sessions
             WHERE mode = 'antigravity_queue'
               AND status IN ('dispatched_to_app', 'running')",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// H41-02 + M41-02: Returns all message IDs currently reserved in `message_deliveries` so sweep
    /// knows which unread missions require session-scoped authenticated ack rather than early-stop fallback.
    pub fn list_reserved_delivery_msg_ids(&self) -> Result<std::collections::HashSet<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT msg_id FROM message_deliveries")?;
        let ids = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<std::collections::HashSet<_>>>()?;
        Ok(ids)
    }

    /// M41-05: Counts upgraded `antigravity_queue` rows carrying `legacy_unclaimed = 1` without
    /// verified pre-Cycle-38 provenance (`legacy_unclaimed_verified = 0`) so operators see them clearly.
    pub fn count_unverified_legacy_sessions(&self) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let cnt: i64 = conn.query_row(
            "SELECT COUNT(*) FROM spawned_sessions
             WHERE mode = 'antigravity_queue'
               AND status IN ('dispatched_to_app', 'running')
               AND legacy_unclaimed != 0
               AND legacy_unclaimed_verified = 0",
            [],
            |r| r.get(0),
        )?;
        Ok(cnt.max(0) as usize)
    }

    /// M38-08 + M39-01 + M39-02 + M40-01 + M41-01 + M41-02 + H38-04 + CL-L39-01 + CL-L39-06:
    /// Single-query global keyset-paginated, sargable, body-free reply scan across ALL canonical
    /// provider aliases (`LOWER(from_provider) IN (...) AND LOWER(to_provider) IN (...)`) with
    /// aligned SQL synthetic/`unresolved_invalid` filtering and `page_limit + 1` continuation!
    /// Guarantees ZERO skipped rows and ZERO duplicates across alias page boundaries even under
    /// 500+ identical-nanosecond ties!
    pub fn list_targeted_peer_replies_for_pair_page(
        &self,
        from_c: &str,
        to_c: &str,
        min_ns: i64,
        before_cursor: Option<(i64, &str)>,
        page_limit: usize,
    ) -> Result<(Vec<SweepMessageMeta>, Option<(i64, String)>)> {
        if page_limit == 0 {
            return Ok((Vec::new(), None));
        }
        let from_aliases = peer_provider_sql_aliases(from_c);
        let to_aliases = peer_provider_sql_aliases(to_c);
        if from_aliases.is_empty() || to_aliases.is_empty() {
            return Ok((Vec::new(), None));
        }
        let conn = self.conn.lock().unwrap();
        let mut params_vec: Vec<rusqlite::types::Value> = Vec::new();
        let mut from_ph = Vec::with_capacity(from_aliases.len());
        for &fa in from_aliases {
            params_vec.push(rusqlite::types::Value::Text(fa.to_string()));
            from_ph.push(format!("?{}", params_vec.len()));
        }
        let mut to_ph = Vec::with_capacity(to_aliases.len());
        for &ta in to_aliases {
            params_vec.push(rusqlite::types::Value::Text(ta.to_string()));
            to_ph.push(format!("?{}", params_vec.len()));
        }
        params_vec.push(rusqlite::types::Value::Integer(min_ns));
        let min_ns_idx = params_vec.len();

        let cursor_clause = if let Some((before_ns, before_id)) = before_cursor {
            params_vec.push(rusqlite::types::Value::Integer(before_ns));
            let b_ns_idx = params_vec.len();
            params_vec.push(rusqlite::types::Value::Text(before_id.to_string()));
            let b_id_idx = params_vec.len();
            format!(
                "AND (created_at_ns < ?{b_ns_idx} OR (created_at_ns = ?{b_ns_idx} AND id < ?{b_id_idx}))"
            )
        } else {
            String::new()
        };
        let fetch_limit = (page_limit as i64).saturating_add(1);
        params_vec.push(rusqlite::types::Value::Integer(fetch_limit));
        let limit_idx = params_vec.len();

        let pred = Self::SQL_SWEEP_NON_SYNTHETIC_VALID;
        let sql = format!(
            "SELECT rowid, id, from_provider, to_provider, project, subject, thread_id,
                    session_outcome, created_at, created_at_ns,
                    checkout_canon_key, checkout_requires_git, checkout_state,
                    COALESCE(execution_verified, 0), rearm_after_rowid
             FROM agent_messages
             WHERE LOWER(from_provider) IN ({})
               AND LOWER(to_provider) IN ({})
               AND created_at_ns >= ?{min_ns_idx}
               AND {pred}
               {cursor_clause}
             ORDER BY created_at_ns DESC, id DESC
             LIMIT ?{limit_idx}",
            from_ph.join(", "),
            to_ph.join(", "),
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt
            .query_map(rusqlite::params_from_iter(params_vec), Self::row_to_sweep_meta)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let has_more = rows.len() > page_limit;
        if has_more {
            rows.truncate(page_limit);
        }
        let next_cursor = if has_more {
            rows.last()
                .map(|r| (r.created_at_ns.unwrap_or(0), r.id.clone()))
        } else {
            None
        };
        Ok((rows, next_cursor))
    }

    /// M38-06 + H38-04: Checks whether a genuinely migrated legacy path-addressed message/reply
    /// (`checkout_state IS NULL`) belongs to a valid, non-invalidated checkout in `known_checkouts`.
    /// Propagates SQLite errors (FAIL CLOSED)!
    fn legacy_path_checkout_intact_conn(
        conn: &rusqlite::Connection,
        path_raw: &str,
    ) -> rusqlite::Result<bool> {
        let p = std::path::Path::new(path_raw);
        if !crate::config::validate_checkout_git_integrity(p) {
            return Ok(false);
        }
        let raw_norm = crate::config::normalize_raw_dir_identity(path_raw);
        if raw_norm.is_empty() {
            return Ok(false);
        }
        let mut stmt = conn.prepare(
            "SELECT raw_norm, repo_path, had_own_git_root, checkout_canon_key FROM known_checkouts",
        )?;
        let rows: Vec<(String, String, i64, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (kn_raw, kn_rp, kn_own, kn_ck) in rows {
            let same_or_desc = raw_norm == kn_raw
                || raw_norm
                    .strip_prefix(&kn_raw)
                    .map(|rest| rest.starts_with('/'))
                    .unwrap_or(false);
            if !same_or_desc {
                continue;
            }
            let kp = std::path::Path::new(&kn_rp);
            let live_root = crate::config::resolve_git_toplevel_path(kp)
                .map(|r| crate::config::normalize_raw_dir_identity(&r.to_string_lossy()));
            let invalidated = if kn_own != 0 {
                !kp.is_dir()
                    || !crate::config::validate_checkout_git_integrity(kp)
                    || live_root.as_deref() != Some(kn_raw.as_str())
            } else {
                let same_subdir_missing = !kp.is_dir() && raw_norm == kn_raw;
                let subdir_drifted = kp.is_dir()
                    && (!crate::config::validate_checkout_git_integrity(kp)
                        || (!kn_ck.is_empty()
                            && kn_ck != kn_raw
                            && crate::config::canonical_repo_key(&kn_rp) != kn_ck));
                same_subdir_missing || subdir_drifted
            };
            if invalidated {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// H38-04 + H39-03 + M38-06: Validates the REPLY side's persisted checkout identity AND
    /// explicit `checkout_state` — failing closed on `'unresolved_invalid'` without EVER falling
    /// back to live ancestor resolution!
    fn resolve_validated_reply_checkout_conn(
        conn: &rusqlite::Connection,
        reply_proj: &str,
        reply_ck_opt: Option<&str>,
        reply_rg_opt: Option<bool>,
        reply_state_opt: Option<&str>,
    ) -> rusqlite::Result<Option<String>> {
        if reply_state_opt == Some("unresolved_invalid") {
            return Ok(None);
        }
        let reply_is_path = reply_proj.contains('/') || reply_proj.contains('\\');
        if !reply_is_path {
            return Ok(canonical_reply_project_key(reply_proj));
        }
        if let Some(persisted_ck) = reply_ck_opt.filter(|s| !s.trim().is_empty()) {
            if !crate::config::validate_persisted_session_checkout(
                reply_proj,
                Some(persisted_ck),
                reply_rg_opt,
            ) {
                return Ok(None);
            }
            return Ok(Some(format!("path:{persisted_ck}")));
        }
        if reply_state_opt == Some("pending_missing") {
            if !crate::config::path_resolves_without_leaf_redirect(std::path::Path::new(reply_proj)) {
                return Ok(None);
            }
            let Ok((live_ck, _)) = crate::config::snapshot_checkout_identity_strict(reply_proj) else {
                return Ok(None);
            };
            let raw_norm = crate::config::normalize_raw_dir_identity(reply_proj);
            if live_ck != raw_norm || !Self::legacy_path_checkout_intact_conn(conn, reply_proj)? {
                return Ok(None);
            }
            return Ok(Some(format!("path:{live_ck}")));
        }
        // H39-03: Only genuinely migrated legacy rows (`checkout_state IS NULL`) may use live legacy fallback!
        if reply_state_opt.is_some() {
            return Ok(None);
        }
        if !Self::legacy_path_checkout_intact_conn(conn, reply_proj)? {
            return Ok(None);
        }
        Ok(canonical_reply_project_key(reply_proj))
    }

    pub fn resolve_validated_reply_pk(
        &self,
        reply_proj: &str,
        reply_ck_opt: Option<&str>,
        reply_rg_opt: Option<bool>,
        reply_state_opt: Option<&str>,
    ) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        Ok(Self::resolve_validated_reply_checkout_conn(
            &conn,
            reply_proj,
            reply_ck_opt,
            reply_rg_opt,
            reply_state_opt,
        )?)
    }

    /// H37-02 + H39-03 + M38-06: Checks whether a target message belongs to its original checkout
    /// — failing closed on `'unresolved_invalid'`, checkout collapse, or SQLite errors!
    fn message_checkout_matches_reply_conn(
        conn: &rusqlite::Connection,
        msg_proj: &str,
        msg_ck_opt: Option<&str>,
        msg_rg_opt: Option<bool>,
        msg_state_opt: Option<&str>,
        reply_pk: &str,
    ) -> rusqlite::Result<bool> {
        if msg_state_opt == Some("unresolved_invalid") {
            return Ok(false);
        }
        let msg_is_path = msg_proj.contains('/') || msg_proj.contains('\\');
        if !msg_is_path {
            return Ok(canonical_reply_project_key(msg_proj)
                .map(|mpk| mpk == reply_pk)
                .unwrap_or(false));
        }
        if let Some(persisted_ck) = msg_ck_opt.filter(|s| !s.trim().is_empty()) {
            if !crate::config::validate_persisted_session_checkout(
                msg_proj,
                Some(persisted_ck),
                msg_rg_opt,
            ) {
                return Ok(false);
            }
            return Ok(format!("path:{persisted_ck}") == reply_pk);
        }
        if msg_state_opt == Some("pending_missing") {
            if !crate::config::path_resolves_without_leaf_redirect(std::path::Path::new(msg_proj)) {
                return Ok(false);
            }
            let Ok((live_ck, _)) = crate::config::snapshot_checkout_identity_strict(msg_proj) else {
                return Ok(false);
            };
            let raw_norm = crate::config::normalize_raw_dir_identity(msg_proj);
            if live_ck != raw_norm || !Self::legacy_path_checkout_intact_conn(conn, msg_proj)? {
                return Ok(false);
            }
            return Ok(format!("path:{live_ck}") == reply_pk);
        }
        if msg_state_opt.is_some() {
            return Ok(false);
        }
        if !Self::legacy_path_checkout_intact_conn(conn, msg_proj)? {
            return Ok(false);
        }
        Ok(canonical_reply_project_key(msg_proj)
            .map(|mpk| mpk == reply_pk)
            .unwrap_or(false))
    }

    /// M38-08 + M39-03 + H37-02 + H38-04 + H39-03: Transactionally loads BOTH the live target
    /// message AND the live authorizing reply (`reply_id`) inside ONE `BEGIN IMMEDIATE` transaction,
    /// revalidating BOTH persisted checkouts, live filesystem integrity, non-synthetic subjects,
    /// H41-03 + H42-02: Prevents pre-rearm historical replies from immediately re-acknowledging an
    /// explicitly rearmed mission! Uses monotonic SQLite `rowid` (immune to coarse Windows wall-clock
    /// ties), with fail-closed nanosecond floor check whenever `rearmed_at_ns` is set!
    fn reply_passes_rearm_floor(
        msg_rearm_after_rowid: Option<i64>,
        msg_rearmed_at_ns: Option<i64>,
        reply_rowid: Option<i64>,
        reply_dt: Option<chrono::DateTime<Utc>>,
    ) -> bool {
        if let Some(floor_rowid) = msg_rearm_after_rowid {
            if let Some(r_rowid) = reply_rowid {
                return r_rowid > floor_rowid;
            }
            if let (Some(r_dt), Some(r_ns)) = (reply_dt, msg_rearmed_at_ns) {
                return r_dt.timestamp_nanos_opt().unwrap_or(0) > r_ns;
            }
            return false;
        }
        if let Some(r_ns) = msg_rearmed_at_ns {
            if let Some(r_dt) = reply_dt {
                return r_dt.timestamp_nanos_opt().unwrap_or(0) > r_ns;
            }
            return false;
        }
        true
    }

    /// provider direction, and strict chronology BEFORE conditionally flipping `'unread' -> 'read'`!
    /// H41-02 + H41-03: Excludes messages reserved in `message_deliveries` AND historical replies
    /// inserted at or before `msg.rearm_after_rowid`!
    pub fn ack_unread_message_for_reply_atomic(
        &self,
        msg_id: &str,
        reply_id: &str,
    ) -> Result<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // H41-02: ProjectFallback MUST NEVER consume a message reserved in `message_deliveries`!
        let reserved_cnt: i64 = tx.query_row(
            "SELECT COUNT(*) FROM message_deliveries WHERE msg_id = ?1",
            params![msg_id],
            |r| r.get(0),
        )?;
        if reserved_cnt > 0 {
            tx.rollback()?;
            return Ok(false);
        }
        #[allow(clippy::type_complexity)]
        let target_opt: Option<(
            String,
            String,
            String,
            String,
            String,
            String,
            Option<String>,
            Option<i64>,
            Option<String>,
            Option<i64>,
            Option<i64>,
        )> = tx
            .query_row(
                "SELECT status, from_provider, to_provider, project, subject, created_at,
                        checkout_canon_key, checkout_requires_git, checkout_state,
                        rearmed_at_ns, rearm_after_rowid
                 FROM agent_messages WHERE id = ?1",
                params![msg_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                        r.get(10)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            status,
            msg_from,
            msg_to,
            msg_proj,
            msg_subject,
            msg_created_at,
            msg_ck,
            msg_rg,
            msg_cs,
            msg_rearmed_ns,
            msg_rearm_after_rowid,
        )) = target_opt
        else {
            tx.rollback()?;
            return Ok(false);
        };
        if status != "unread" || crate::master_relay::is_synthetic_dispatch_subject(&msg_subject) {
            tx.rollback()?;
            return Ok(false);
        }
        #[allow(clippy::type_complexity)]
        let reply_opt: Option<(
            i64,
            String,
            String,
            String,
            String,
            String,
            Option<String>,
            Option<i64>,
            Option<String>,
        )> = tx
            .query_row(
                "SELECT rowid, from_provider, to_provider, project, subject, created_at,
                        checkout_canon_key, checkout_requires_git, checkout_state
                 FROM agent_messages WHERE id = ?1",
                params![reply_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            reply_rowid,
            reply_from,
            reply_to,
            reply_proj,
            reply_subject,
            reply_created_at,
            reply_ck,
            reply_rg,
            reply_cs,
        )) = reply_opt
        else {
            tx.rollback()?;
            return Ok(false);
        };
        if crate::master_relay::is_synthetic_dispatch_subject(&reply_subject) {
            tx.rollback()?;
            return Ok(false);
        }
        let reply_dt = chrono::DateTime::parse_from_rfc3339(&reply_created_at)
            .ok()
            .map(|dt| dt.with_timezone(&Utc));
        let msg_dt = chrono::DateTime::parse_from_rfc3339(&msg_created_at)
            .ok()
            .map(|dt| dt.with_timezone(&Utc));
        if !Self::reply_passes_rearm_floor(
            msg_rearm_after_rowid,
            msg_rearmed_ns,
            Some(reply_rowid),
            reply_dt,
        ) {
            tx.rollback()?;
            return Ok(false);
        }
        if !peer_reply_matches_message(
            &reply_from,
            &reply_to,
            &msg_from,
            &msg_to,
            reply_dt,
            msg_dt,
            true,
            Some(reply_id),
            Some(msg_id),
        ) {
            tx.rollback()?;
            return Ok(false);
        }
        // M39-03: Revalidate the REPLY checkout LIVE inside the final write transaction!
        let Some(live_reply_pk) = Self::resolve_validated_reply_checkout_conn(
            &tx,
            &reply_proj,
            reply_ck.as_deref(),
            reply_rg.map(|v| v != 0),
            reply_cs.as_deref(),
        )?
        else {
            tx.rollback()?;
            return Ok(false);
        };
        // Revalidate the TARGET checkout LIVE inside the same write transaction!
        if !Self::message_checkout_matches_reply_conn(
            &tx,
            &msg_proj,
            msg_ck.as_deref(),
            msg_rg.map(|v| v != 0),
            msg_cs.as_deref(),
            &live_reply_pk,
        )? {
            tx.rollback()?;
            return Ok(false);
        }
        let updated = tx.execute(
            "UPDATE agent_messages SET status = 'read'
             WHERE id = ?1 AND status = 'unread'
               AND NOT EXISTS (SELECT 1 FROM message_deliveries md WHERE md.msg_id = ?1)",
            params![msg_id],
        )?;
        tx.commit()?;
        Ok(updated > 0)
    }

    /// H42-01: Reservation-aware message status transition!
    /// Prevents generic HTTP `/ack` or MCP `mark_read` from silently acknowledging a message with
    /// an active/protected `message_deliveries` reservation without verified collector authority.
    /// H42-01 + H43-01 + H43-04: Internal transactional message-status guard shared by BOTH
    /// REST `PATCH /api/orchestrator/messages/{id}` AND atomic MCP `equinox_agent_inbox(mark_read=true)`:
    /// - Protects ALL non-completed `message_deliveries` rows unconditionally: requires a matching
    ///   non-empty `session_claim_token` on an active `dispatched_to_app`/`running` relay (NO
    ///   tokenless legacy exemption!).
    /// - Blocks setting `status = 'unread'` whenever ANY `message_deliveries` row exists (must use `/rearm`).
    /// - Optionally enforces exact `expected_generation` matching `agent_messages.delivery_generation`.
    fn mark_agent_message_status_in_tx(
        tx: &rusqlite::Transaction<'_>,
        id: &str,
        status: &str,
        session_claim_token: Option<&str>,
        expected_generation: Option<i64>,
    ) -> Result<MarkMessageStatusOutcome> {
        if !matches!(status, "unread" | "read" | "ack") {
            return Ok(MarkMessageStatusOutcome::ProtectedDeliveryConflict(format!(
                "Status de mensagem inválido `{status}` — use `unread`, `read` ou `ack`."
            )));
        }
        let msg_row: Option<(String, i64, Option<String>)> = tx
            .query_row(
                "SELECT status, COALESCE(delivery_generation, 0), rearm_provenance
                 FROM agent_messages WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((cur_status, cur_gen, cur_prov)) = msg_row else {
            return Ok(MarkMessageStatusOutcome::NotFound);
        };
        match expected_generation {
            Some(exp_gen) if cur_gen != exp_gen => {
                return Ok(MarkMessageStatusOutcome::ProtectedDeliveryConflict(format!(
                    "Mensagem `{id}` mudou de geração ({exp_gen} -> {cur_gen}) — recarregue o snapshot atual."
                )));
            }
            // H44-03: Rearmed missions (`delivery_generation > 0`) MUST supply a matching
            // `expected_generation` so a delayed REST acknowledgement can never consume a newer generation!
            None if cur_gen > 0 => {
                return Ok(MarkMessageStatusOutcome::ProtectedDeliveryConflict(format!(
                    "Mensagem `{id}` já foi rearmada (geração {cur_gen}) — informe `expected_generation` do snapshot atual para evitar confirmação atrasada."
                )));
            }
            _ => {}
        }
        // H47-03: Reject generic PATCH transitions back to `unread` on rearmed or staged-ambiguous
        // missions! Reopening a consumed rearmed mission MUST go through `/rearm` so a fresh
        // monotonic `delivery_generation` and `rearm_after_rowid` floor are issued atomically!
        if status == "unread" && cur_status != "unread" {
            let has_rearm_tombstone: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM message_delivery_rearms WHERE msg_id = ?1)",
                    params![id],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0)
                != 0;
            if cur_gen > 0
                || cur_prov.as_deref() == Some("staged_unverified")
                || has_rearm_tombstone
            {
                return Ok(MarkMessageStatusOutcome::ProtectedDeliveryConflict(format!(
                    "Mensagem rearmada `{id}` (geração {cur_gen}) não pode ser reaberta via PATCH `status=unread` — use `/rearm` com `expected_generation`."
                )));
            }
        }
        #[allow(clippy::type_complexity)]
        let res_opt: Option<(String, String, Option<String>, Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT md.session_id, md.status, ss.mode, ss.status, ss.claim_token
                 FROM message_deliveries md
                 LEFT JOIN spawned_sessions ss ON ss.id = md.session_id
                 WHERE md.msg_id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        if let Some((sess_id, md_status, sess_mode_opt, sess_status_opt, sess_claim_tok_opt)) = res_opt {
            if status == "unread" {
                return Ok(MarkMessageStatusOutcome::ProtectedDeliveryConflict(format!(
                    "Mensagem `{id}` possui registro em `message_deliveries` (`{md_status}` na sessão `{sess_id}`) — use `/rearm` para reabrir com segurança."
                )));
            }
            if md_status != "completed" {
                let is_relay = sess_mode_opt.as_deref() == Some("antigravity_queue");
                let active_relay_handoff = is_relay
                    && md_status == "active"
                    && matches!(
                        sess_status_opt.as_deref(),
                        Some("dispatched_to_app") | Some("running")
                    );
                if !active_relay_handoff {
                    return Ok(MarkMessageStatusOutcome::ProtectedDeliveryConflict(format!(
                        "Mensagem `{id}` está protegida em `{md_status}` na sessão `{sess_id}` (`{}`) — aguarde coleta/conclusão ou use `/rearm`.",
                        sess_status_opt.as_deref().unwrap_or("unknown")
                    )));
                }
                let cur_tok = sess_claim_tok_opt
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let provided_tok = session_claim_token
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                // H43-01: Unconditionally require a matching non-empty collector claim_token
                // (ZERO tokenless legacy exemption on generic REST/MCP message mutations!).
                let authorized = matches!(
                    (cur_tok, provided_tok),
                    (Some(expected), Some(actual)) if actual == expected
                );
                if !authorized {
                    return Ok(MarkMessageStatusOutcome::ProtectedDeliveryConflict(format!(
                        "Mensagem `{id}` possui entrega protegida (`{md_status}`) na sessão `{sess_id}` — forneça `session_claim_token` válido ou use `/rearm`."
                    )));
                }
            }
        }
        let updated = tx.execute(
            "UPDATE agent_messages
             SET status = ?2,
                 rearm_provenance = 'authoritative'
             WHERE id = ?1 AND COALESCE(delivery_generation, 0) = ?3",
            params![id, status, cur_gen],
        )?;
        if updated > 0 {
            let now_iso = Utc::now().to_rfc3339();
            Self::clear_rearm_ambiguity_records_tx(tx, id, &now_iso)?;
        }
        Ok(if updated > 0 {
            MarkMessageStatusOutcome::Updated
        } else {
            MarkMessageStatusOutcome::ProtectedDeliveryConflict(format!(
                "Mensagem `{id}` foi modificada concorrentemente."
            ))
        })
    }

    /// M46-01: Atomically clears any stale legacy-ambiguity / quarantine evidence for `msg_id`
    /// whenever `msg_id` undergoes an authoritative post-migration status transition or explicit `/rearm`.
    fn clear_rearm_ambiguity_records_tx(
        tx: &rusqlite::Transaction<'_>,
        msg_id: &str,
        now_iso: &str,
    ) -> rusqlite::Result<()> {
        let amb_raw_opt: Option<String> = tx
            .query_row(
                "SELECT value FROM schema_meta WHERE key = 'c47_ambiguous_legacy_rearms'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(raw) = amb_raw_opt {
            if let Ok(mut list) = serde_json::from_str::<Vec<AmbiguousLegacyRearmRecord>>(&raw) {
                let before = list.len();
                list.retain(|r| r.id != msg_id);
                if list.len() != before {
                    let updated = serde_json::to_string(&list).unwrap_or_else(|_| "[]".into());
                    tx.execute(
                        "INSERT OR REPLACE INTO schema_meta (key, value, updated_at)
                         VALUES ('c47_ambiguous_legacy_rearms', ?1, ?2)",
                        params![updated, now_iso],
                    )?;
                }
            }
        }
        for key in [
            "c46_questionable_staged_rearm_ids",
            "c46_quarantined_metadata_conflicts",
            "c45_ambiguous_legacy_rearm_ids",
        ] {
            let raw_opt: Option<String> = tx
                .query_row(
                    "SELECT value FROM schema_meta WHERE key = ?1",
                    params![key],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(raw) = raw_opt {
                if let Ok(mut list) = serde_json::from_str::<Vec<String>>(&raw) {
                    let before = list.len();
                    list.retain(|x| x != msg_id);
                    if list.len() != before {
                        let updated = serde_json::to_string(&list).unwrap_or_else(|_| "[]".into());
                        tx.execute(
                            "INSERT OR REPLACE INTO schema_meta (key, value, updated_at)
                             VALUES (?1, ?2, ?3)",
                            params![key, updated, now_iso],
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn mark_agent_message_status_authorized_gen(
        &self,
        id: &str,
        status: &str,
        session_claim_token: Option<&str>,
        expected_generation: Option<i64>,
    ) -> Result<MarkMessageStatusOutcome> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let outcome = Self::mark_agent_message_status_in_tx(
            &tx,
            id,
            status,
            session_claim_token,
            expected_generation,
        )?;
        if matches!(outcome, MarkMessageStatusOutcome::Updated) {
            tx.commit()?;
        } else {
            tx.rollback()?;
        }
        Ok(outcome)
    }

    #[cfg(test)]
    pub fn mark_agent_message_status_authorized(
        &self,
        id: &str,
        status: &str,
        session_claim_token: Option<&str>,
    ) -> Result<MarkMessageStatusOutcome> {
        self.mark_agent_message_status_authorized_gen(id, status, session_claim_token, None)
    }

    /// H44-03: Lists agent messages WITH their monotonic `delivery_generation` so REST/MCP
    /// callers can pass `expected_generation` when confirming previously rearmed missions!
    pub fn list_agent_messages_with_generation(
        &self,
        to_provider: Option<&str>,
        unread_only: bool,
        limit: usize,
    ) -> Result<Vec<AgentMessageSnapshot>> {
        let conn = self.conn.lock().unwrap();
        let tf = to_provider
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty() && s != "all");
        let row_to_snap = |row: &rusqlite::Row<'_>| -> rusqlite::Result<AgentMessageSnapshot> {
            let message = Self::row_to_agent_message(row)?;
            let delivery_generation: i64 = row.get(11)?;
            Ok(AgentMessageSnapshot {
                message,
                delivery_generation,
            })
        };
        let rows: Vec<AgentMessageSnapshot> = match (unread_only, tf) {
            (true, Some(target)) => {
                let mut stmt = conn.prepare(
                    "SELECT id, from_provider, to_provider, project, subject, body, thread_id, kind, session_outcome, status, created_at, COALESCE(delivery_generation, 0)
                     FROM agent_messages
                     WHERE status = 'unread'
                       AND (LOWER(to_provider) = ?1 OR LOWER(to_provider) = 'all')
                     ORDER BY COALESCE(created_at_ns, 0) DESC, created_at DESC LIMIT ?2",
                )?;
                stmt.query_map(params![target, limit as i64], row_to_snap)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
            (true, None) => {
                let mut stmt = conn.prepare(
                    "SELECT id, from_provider, to_provider, project, subject, body, thread_id, kind, session_outcome, status, created_at, COALESCE(delivery_generation, 0)
                     FROM agent_messages
                     WHERE status = 'unread'
                     ORDER BY COALESCE(created_at_ns, 0) DESC, created_at DESC LIMIT ?1",
                )?;
                stmt.query_map(params![limit as i64], row_to_snap)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
            (false, Some(target)) => {
                let mut stmt = conn.prepare(
                    "SELECT id, from_provider, to_provider, project, subject, body, thread_id, kind, session_outcome, status, created_at, COALESCE(delivery_generation, 0)
                     FROM agent_messages
                     WHERE LOWER(to_provider) = ?1 OR LOWER(to_provider) = 'all'
                     ORDER BY COALESCE(created_at_ns, 0) DESC, created_at DESC LIMIT ?2",
                )?;
                stmt.query_map(params![target, limit as i64], row_to_snap)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
            (false, None) => {
                let mut stmt = conn.prepare(
                    "SELECT id, from_provider, to_provider, project, subject, body, thread_id, kind, session_outcome, status, created_at, COALESCE(delivery_generation, 0)
                     FROM agent_messages
                     ORDER BY COALESCE(created_at_ns, 0) DESC, created_at DESC LIMIT ?1",
                )?;
                stmt.query_map(params![limit as i64], row_to_snap)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
        };
        Ok(rows)
    }

    /// H43-04 + H44-03 + L43-02: Reads agent inbox (with `delivery_generation`) and (when
    /// `mark_read == true`) conditionally marks eligible rows read inside ONE `BEGIN IMMEDIATE`
    /// transaction so a concurrent `/rearm` CANNOT interleave between inbox selection and mutation,
    /// returning explicit `marked_read_ids` and `protected_conflicts`!
    pub fn read_agent_inbox_atomic(
        &self,
        to_provider: Option<&str>,
        unread_only: bool,
        limit: usize,
        mark_read: bool,
        session_claim_token: Option<&str>,
    ) -> Result<InboxReadOutcome> {
        if !mark_read {
            let messages = self.list_agent_messages_with_generation(to_provider, unread_only, limit)?;
            return Ok(InboxReadOutcome {
                messages,
                marked_read_ids: Vec::new(),
                protected_conflicts: Vec::new(),
            });
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let tf = to_provider
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty() && s != "all");
        let row_with_gen = |row: &rusqlite::Row<'_>| -> rusqlite::Result<AgentMessageSnapshot> {
            let message = Self::row_to_agent_message(row)?;
            let delivery_generation: i64 = row.get(11)?;
            Ok(AgentMessageSnapshot {
                message,
                delivery_generation,
            })
        };
        let rows: Vec<AgentMessageSnapshot> = match (unread_only, tf) {
            (true, Some(target)) => {
                let mut stmt = tx.prepare(
                    "SELECT id, from_provider, to_provider, project, subject, body, thread_id, kind, session_outcome, status, created_at, COALESCE(delivery_generation, 0)
                     FROM agent_messages
                     WHERE status = 'unread'
                       AND (LOWER(to_provider) = ?1 OR LOWER(to_provider) = 'all')
                     ORDER BY COALESCE(created_at_ns, 0) DESC, created_at DESC LIMIT ?2",
                )?;
                stmt.query_map(params![target, limit as i64], row_with_gen)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
            (true, None) => {
                let mut stmt = tx.prepare(
                    "SELECT id, from_provider, to_provider, project, subject, body, thread_id, kind, session_outcome, status, created_at, COALESCE(delivery_generation, 0)
                     FROM agent_messages
                     WHERE status = 'unread'
                     ORDER BY COALESCE(created_at_ns, 0) DESC, created_at DESC LIMIT ?1",
                )?;
                stmt.query_map(params![limit as i64], row_with_gen)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
            (false, Some(target)) => {
                let mut stmt = tx.prepare(
                    "SELECT id, from_provider, to_provider, project, subject, body, thread_id, kind, session_outcome, status, created_at, COALESCE(delivery_generation, 0)
                     FROM agent_messages
                     WHERE LOWER(to_provider) = ?1 OR LOWER(to_provider) = 'all'
                     ORDER BY COALESCE(created_at_ns, 0) DESC, created_at DESC LIMIT ?2",
                )?;
                stmt.query_map(params![target, limit as i64], row_with_gen)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
            (false, None) => {
                let mut stmt = tx.prepare(
                    "SELECT id, from_provider, to_provider, project, subject, body, thread_id, kind, session_outcome, status, created_at, COALESCE(delivery_generation, 0)
                     FROM agent_messages
                     ORDER BY COALESCE(created_at_ns, 0) DESC, created_at DESC LIMIT ?1",
                )?;
                stmt.query_map(params![limit as i64], row_with_gen)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
        };
        let mut messages = Vec::with_capacity(rows.len());
        let mut marked_read_ids = Vec::new();
        let mut protected_conflicts = Vec::new();
        for snap in rows {
            match Self::mark_agent_message_status_in_tx(
                &tx,
                &snap.message.id,
                "read",
                session_claim_token,
                Some(snap.delivery_generation),
            )? {
                MarkMessageStatusOutcome::Updated => marked_read_ids.push(snap.message.id.clone()),
                MarkMessageStatusOutcome::ProtectedDeliveryConflict(reason) => {
                    protected_conflicts.push((snap.message.id.clone(), reason));
                }
                MarkMessageStatusOutcome::NotFound => {}
            }
            messages.push(snap);
        }
        tx.commit()?;
        Ok(InboxReadOutcome {
            messages,
            marked_read_ids,
            protected_conflicts,
        })
    }

    #[cfg(test)]
    pub fn mark_agent_message_status(&self, id: &str, status: &str) -> Result<bool> {
        Ok(matches!(
            self.mark_agent_message_status_authorized(id, status, None)?,
            MarkMessageStatusOutcome::Updated
        ))
    }

    /// H39-02 + H40-01 + H41-03 + H41-04 + M42-05 + CL-L39-03: Explicit operator re-arm for
    /// uncertain or post-handoff failed deliveries (`'uncertain_timeout'` | `'failed_after_handoff'`
    /// ONLY — NEVER touches `'active'` or `'completed'` rows!):
    /// 1. Atomically increments monotonic `agent_messages.delivery_generation` (`new_gen`).
    /// 2. Strips `msg_id` from EVERY historical `spawned_sessions` row's `delivered_msg_ids` AND
    ///    `delivered_msg_generations` AND records `(msg_id, sid, rearmed_at, rearmed_at_ns, new_gen)`
    ///    tombstones in `message_delivery_rearms`.
    /// 3. Deletes `msg_id` from `message_deliveries`.
    /// 4. Transactionally restores `agent_messages.status = 'unread'`, stamps `delivery_generation`,
    ///    `rearmed_at_ns`, and `rearm_after_rowid` so historical replies cannot re-consume it and
    ///    post-rearm sessions remain distinguishable even under equal/rolled-back timestamps!
    #[cfg(test)]
    pub fn rearm_message_delivery(&self, msg_id: &str) -> Result<Option<(String, String)>> {
        self.rearm_message_delivery_with_expected(msg_id, None)
    }

    /// M46-01: State-bound & generation-guarded explicit operator re-arm!
    /// - Protected ledger deliveries (`uncertain_timeout` | `failed_after_handoff`): if
    ///   `expected_generation` is supplied, requires exact match with `agent_messages.delivery_generation`.
    /// - Ownerless ambiguous staged legacy rows (`c47_ambiguous_legacy_rearms`): REQUIRES matching
    ///   `expected_generation == Some(rec.generation)`, unchanged live `(status, delivery_generation)`,
    ///   AND `rearm_provenance == 'staged_unverified'` — any subsequent legitimate ack invalidates it!
    pub fn rearm_message_delivery_with_expected(
        &self,
        msg_id: &str,
        expected_generation: Option<i64>,
    ) -> Result<Option<(String, String)>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row_opt: Option<(String, String)> = tx
            .query_row(
                "SELECT session_id, status FROM message_deliveries WHERE msg_id = ?1",
                params![msg_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        let now_iso = Utc::now().to_rfc3339();
        let now_ns = parse_rfc3339_utc_nanos(&now_iso).unwrap_or(0);
        let Some((session_id, status)) = row_opt else {
            // M46-01: Ownerless ambiguous staged recovery MUST pass matching `expected_generation`
            // AND match the exact state-bound `(status, generation)` recorded at migration time!
            let Some(exp_gen) = expected_generation else {
                tx.rollback()?;
                return Ok(None);
            };
            let amb_raw_opt: Option<String> = tx
                .query_row(
                    "SELECT value FROM schema_meta WHERE key = 'c47_ambiguous_legacy_rearms'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            let amb_list: Vec<AmbiguousLegacyRearmRecord> = amb_raw_opt
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            let Some(rec) = amb_list.iter().find(|r| r.id == msg_id) else {
                tx.rollback()?;
                return Ok(None);
            };
            if exp_gen != rec.generation {
                tx.rollback()?;
                return Ok(None);
            }
            #[allow(clippy::type_complexity)]
            let msg_meta_opt: Option<(String, Option<String>, String, i64, Option<String>)> = tx
                .query_row(
                    "SELECT to_provider, checkout_canon_key, status, COALESCE(delivery_generation, 0), rearm_provenance
                     FROM agent_messages WHERE id = ?1",
                    params![msg_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?;
            let Some((tp, ck_opt, live_status, prev_gen, prov_opt)) = msg_meta_opt else {
                tx.rollback()?;
                return Ok(None);
            };
            if live_status != rec.status
                || prev_gen != rec.generation
                || prov_opt.as_deref() != Some("staged_unverified")
            {
                tx.rollback()?;
                return Ok(None);
            }
            let new_gen = prev_gen.saturating_add(1);
            let max_msg_rowid: i64 = tx.query_row(
                "SELECT COALESCE(MAX(rowid), 0) FROM agent_messages",
                [],
                |r| r.get(0),
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO message_delivery_rearms
                 (msg_id, session_id, rearmed_at, rearmed_at_ns, rearmed_generation)
                 VALUES (?1, 'operator_legacy_recovery', ?2, ?3, ?4)",
                params![msg_id, now_iso, now_ns, new_gen],
            )?;
            tx.execute(
                "UPDATE agent_messages
                 SET status = 'unread',
                     rearmed_at_ns = ?2,
                     rearm_after_rowid = ?3,
                     delivery_generation = ?4,
                     rearm_provenance = 'authoritative'
                 WHERE id = ?1",
                params![msg_id, now_ns, max_msg_rowid, new_gen],
            )?;
            Self::clear_rearm_ambiguity_records_tx(&tx, msg_id, &now_iso)?;
            tx.commit()?;
            return Ok(Some((tp, ck_opt.unwrap_or_default())));
        };
        if !matches!(status.as_str(), "uncertain_timeout" | "failed_after_handoff") {
            tx.rollback()?;
            return Ok(None);
        }
        let prev_gen: i64 = tx
            .query_row(
                "SELECT COALESCE(delivery_generation, 0) FROM agent_messages WHERE id = ?1",
                params![msg_id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        match expected_generation {
            Some(exp_gen) if exp_gen != prev_gen => {
                tx.rollback()?;
                return Ok(None);
            }
            // M47-05: Protected `/rearm` for previously rearmed missions (`prev_gen > 0`) MUST
            // supply matching `expected_generation` so a duplicated generationless retry from an
            // earlier failure can NEVER silently reopen a subsequent replacement delivery!
            None if prev_gen > 0 => {
                tx.rollback()?;
                return Ok(None);
            }
            _ => {}
        }
        let new_gen = prev_gen.saturating_add(1);

        // H41-04 + H42-03: Find ALL historical sessions referencing `msg_id`, strip `msg_id` from
        // BOTH `delivered_msg_ids` and `delivered_msg_generations`, and record tombstones!
        let mut owner_stmt = tx.prepare(
            "SELECT id, target_provider, checkout_canon_key, COALESCE(delivered_msg_ids, '[]'),
                    COALESCE(delivered_msg_generations, '{}')
             FROM spawned_sessions
             WHERE id = ?1 OR INSTR(COALESCE(delivered_msg_ids, '[]'), ?2) > 0",
        )?;
        #[allow(clippy::type_complexity)]
        let owner_rows: Vec<(String, String, Option<String>, String, String)> = owner_stmt
            .query_map(params![session_id, msg_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(owner_stmt);

        let mut target_provider = String::new();
        let mut checkout_ck = String::new();
        let mut recorded_primary = false;
        for (sid, tp, ck_opt, ids_json, gens_json) in owner_rows {
            let mut ids: Vec<String> = serde_json::from_str(&ids_json).unwrap_or_default();
            let mut gens: std::collections::HashMap<String, i64> =
                serde_json::from_str(&gens_json).unwrap_or_default();
            let had_msg = ids.iter().any(|x| x == msg_id);
            if sid == session_id {
                target_provider = tp;
                checkout_ck = ck_opt.unwrap_or_default();
                recorded_primary = true;
            }
            if had_msg || sid == session_id {
                tx.execute(
                    "INSERT OR REPLACE INTO message_delivery_rearms
                     (msg_id, session_id, rearmed_at, rearmed_at_ns, rearmed_generation)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![msg_id, sid, now_iso, now_ns, new_gen],
                )?;
                if had_msg || gens.contains_key(msg_id) {
                    ids.retain(|x| x != msg_id);
                    gens.remove(msg_id);
                    let new_ids_json = serde_json::to_string(&ids).unwrap_or_else(|_| "[]".into());
                    let new_gens_json = serde_json::to_string(&gens).unwrap_or_else(|_| "{}".into());
                    let new_trusted: i64 = if ids.is_empty() { 0 } else { 1 };
                    tx.execute(
                        "UPDATE spawned_sessions
                         SET delivered_msg_ids = ?2,
                             delivered_msg_generations = ?3,
                             delivery_trusted = MIN(delivery_trusted, ?4)
                         WHERE id = ?1",
                        params![sid, new_ids_json, new_gens_json, new_trusted],
                    )?;
                }
            }
        }
        if !recorded_primary {
            tx.execute(
                "INSERT OR REPLACE INTO message_delivery_rearms
                 (msg_id, session_id, rearmed_at, rearmed_at_ns, rearmed_generation)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![msg_id, session_id, now_iso, now_ns, new_gen],
            )?;
        }
        tx.execute(
            "DELETE FROM message_deliveries WHERE msg_id = ?1",
            params![msg_id],
        )?;
        let max_msg_rowid: i64 = tx.query_row(
            "SELECT COALESCE(MAX(rowid), 0) FROM agent_messages",
            [],
            |r| r.get(0),
        )?;
        tx.execute(
            "UPDATE agent_messages
             SET status = 'unread',
                 rearmed_at_ns = ?2,
                 rearm_after_rowid = ?3,
                 delivery_generation = ?4,
                 rearm_provenance = 'authoritative'
             WHERE id = ?1",
            params![msg_id, now_ns, max_msg_rowid, new_gen],
        )?;
        Self::clear_rearm_ambiguity_records_tx(&tx, msg_id, &now_iso)?;
        tx.commit()?;
        Ok(Some((target_provider, checkout_ck)))
    }

    /// M31-03 + M31-04 + H38-04 + H39-03 + H40-02 + H41-01 + M41-05 + L41-01: Unified fallible
    /// session-scoped acknowledgement classifier shared by BOTH immediate reply ack AND sweep!
    #[allow(clippy::too_many_arguments)]
    pub fn classify_session_ack_scope_with_checkout(
        &self,
        replier: &str,
        project: &str,
        reply_ck_opt: Option<&str>,
        reply_rg_opt: Option<bool>,
        reply_state_opt: Option<&str>,
        reply_outcome: Option<AgentMessageOutcome>,
        reply_execution_verified: bool,
        session_claim_token: Option<&str>,
        thread_id: Option<&str>,
    ) -> Result<SessionAckScope> {
        let conn = self.conn.lock().unwrap();
        Ok(Self::classify_session_ack_scope_conn(
            &conn,
            replier,
            project,
            reply_ck_opt,
            reply_rg_opt,
            reply_state_opt,
            reply_outcome,
            reply_execution_verified,
            session_claim_token,
            thread_id,
        )?)
    }

    fn is_session_shaped_thread_id(tid: &str) -> bool {
        tid.as_bytes()
            .get(..4)
            .map(|prefix| prefix.eq_ignore_ascii_case(b"ses_"))
            .unwrap_or(false)
    }

    #[allow(clippy::too_many_arguments)]
    fn classify_session_ack_scope_conn(
        conn: &rusqlite::Connection,
        replier: &str,
        project: &str,
        reply_ck_opt: Option<&str>,
        reply_rg_opt: Option<bool>,
        reply_state_opt: Option<&str>,
        _reply_outcome: Option<AgentMessageOutcome>,
        reply_execution_verified: bool,
        session_claim_token: Option<&str>,
        thread_id: Option<&str>,
    ) -> rusqlite::Result<SessionAckScope> {
        let Some(tid) = thread_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(SessionAckScope::ProjectFallback);
        };
        #[allow(clippy::type_complexity)]
        let sess_info_opt: Option<(
            String,
            String,
            String,
            i64,
            Option<String>,
            Option<i64>,
            String,
            String,
            Option<String>,
            i64,
            i64,
        )> = conn
            .query_row(
                "SELECT target_provider, repo_path, COALESCE(delivered_msg_ids, '[]'),
                        COALESCE(delivery_trusted, 0), checkout_canon_key, checkout_requires_git,
                        mode, status, claim_token, COALESCE(legacy_unclaimed, 0),
                        COALESCE(legacy_unclaimed_verified, 0)
                 FROM spawned_sessions WHERE id = ?1",
                params![tid],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<i64>>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, Option<String>>(8)?,
                        r.get::<_, i64>(9)?,
                        r.get::<_, i64>(10)?,
                    ))
                },
            )
            .optional()?;
        let Some(sess_info) = sess_info_opt else {
            if Self::is_session_shaped_thread_id(tid) {
                return Ok(SessionAckScope::SuppressFallback);
            }
            return Ok(SessionAckScope::ProjectFallback);
        };
        let (
            target_prov,
            sess_repo_path,
            ids_json,
            trusted_flag,
            persisted_ck,
            req_git_i,
            sess_mode,
            sess_status,
            sess_claim_tok_opt,
            legacy_unclaimed_i,
            legacy_unclaimed_verified_i,
        ) = sess_info;
        if trusted_flag == 0 {
            return Ok(SessionAckScope::SuppressFallback);
        }
        // H40-02 + H41-01 + M41-05: Uncollected `queued` Relay sessions NEVER acknowledge source
        // missions, AND EVERY acknowledgment against an `antigravity_queue` delivery — REGARDLESS of
        // declared `session_outcome` (`None`, `Progress`, `Blocked`, `Succeeded`, `Failed`)! — MUST
        // prove authenticated collector ownership (`reply_execution_verified`, matching
        // `session_claim_token`, or verified pre-Cycle-38 `legacy_unclaimed_verified != 0`)!
        if sess_mode == "antigravity_queue" {
            if sess_status == "queued" {
                return Ok(SessionAckScope::SuppressFallback);
            }
            let cur_tok = sess_claim_tok_opt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let provided_tok = session_claim_token
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let auth_ok = if reply_execution_verified {
                true
            } else if let Some(expected) = cur_tok {
                provided_tok == Some(expected)
            } else {
                legacy_unclaimed_i != 0
                    && legacy_unclaimed_verified_i != 0
                    && provided_tok.is_none()
            };
            if !auth_ok {
                return Ok(SessionAckScope::SuppressFallback);
            }
        }
        let req_git_opt = req_git_i.map(|v| v != 0);
        if !crate::config::validate_persisted_session_checkout(
            &sess_repo_path,
            persisted_ck.as_deref(),
            req_git_opt,
        ) {
            return Ok(SessionAckScope::SuppressFallback);
        }
        let expected_sess_canon = persisted_ck.as_deref().unwrap_or("");
        let ids: Vec<String> = serde_json::from_str(&ids_json).unwrap_or_default();
        let reply_is_path = project.contains('/') || project.contains('\\');
        let validated_reply_pk = if reply_is_path {
            Self::resolve_validated_reply_checkout_conn(
                conn,
                project,
                reply_ck_opt,
                reply_rg_opt,
                reply_state_opt,
            )?
        } else {
            None
        };
        let target_matches = match (
            canonical_peer_provider(&target_prov),
            canonical_peer_provider(replier),
        ) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        };
        let expected_path_pk = format!("path:{expected_sess_canon}");
        let checkout_matches = !expected_sess_canon.is_empty()
            && validated_reply_pk.as_deref() == Some(expected_path_pk.as_str());
        if target_matches && checkout_matches && !ids.is_empty() {
            Ok(SessionAckScope::DeliveredIds(ids))
        } else {
            Ok(SessionAckScope::SuppressFallback)
        }
    }

    #[cfg(test)]
    pub fn ack_replied_peer_messages(
        &self,
        replier: &str,
        recipient: &str,
        project: &str,
    ) -> Result<usize> {
        self.ack_replied_peer_messages_for_thread(replier, recipient, project, None)
    }

    /// M35-02 + M35-04 + H38-04 + H39-03 + H40-02 + H41-01 + H41-03 + L41-01: Transactionally
    /// validates live trusted session authority, unconditional collector ownership on Relay
    /// deliveries, reply row existence & `rearm_after_rowid` chronology, persisted checkout identity
    /// on BOTH reply and target message, AND canonical provider identity!
    #[allow(clippy::too_many_arguments)]
    pub fn ack_message_if_session_still_trusted_atomic(
        &self,
        msg_id: &str,
        session_id: &str,
        reply_id: &str,
        replier: &str,
        recipient: &str,
        reply_project: &str,
        reply_ck_opt: Option<&str>,
        reply_rg_opt: Option<bool>,
        reply_state_opt: Option<&str>,
        reply_outcome: Option<AgentMessageOutcome>,
        reply_execution_verified: bool,
    ) -> Result<bool> {
        let Some(r_from) = canonical_peer_provider(replier) else {
            return Ok(false);
        };
        let Some(r_to) = canonical_peer_provider(recipient) else {
            return Ok(false);
        };
        if !matches!(r_from, "claude" | "codex" | "gemini" | "dashboard")
            || !matches!(r_to, "claude" | "codex" | "gemini" | "dashboard")
            || r_from == r_to
            || reply_project.trim().is_empty()
        {
            return Ok(false);
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // Re-read authoritative reply row metadata (`rowid`, `created_at`, `execution_verified`)
        // inside the final write transaction!
        let reply_live: Option<(i64, String, i64)> = tx
            .query_row(
                "SELECT rowid, created_at, COALESCE(execution_verified, 0)
                 FROM agent_messages WHERE id = ?1",
                params![reply_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((reply_rowid, reply_created_at, db_exec_ver)) = reply_live else {
            tx.rollback()?;
            return Ok(false);
        };
        let effective_exec_verified = reply_execution_verified && db_exec_ver != 0;
        let allowed = match Self::classify_session_ack_scope_conn(
            &tx,
            r_from,
            reply_project,
            reply_ck_opt,
            reply_rg_opt,
            reply_state_opt,
            reply_outcome,
            effective_exec_verified,
            None,
            Some(session_id),
        )? {
            SessionAckScope::DeliveredIds(ids) => ids.iter().any(|id| id == msg_id),
            SessionAckScope::SuppressFallback | SessionAckScope::ProjectFallback => false,
        };
        if !allowed {
            tx.rollback()?;
            return Ok(false);
        }
        let sess_ck: Option<String> = tx
            .query_row(
                "SELECT checkout_canon_key FROM spawned_sessions WHERE id = ?1",
                params![session_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten()
            .filter(|s| !s.trim().is_empty());
        let Some(expected_sess_ck) = sess_ck else {
            tx.rollback()?;
            return Ok(false);
        };
        #[allow(clippy::type_complexity)]
        let msg_meta: Option<(
            String,
            String,
            String,
            String,
            Option<String>,
            Option<i64>,
            Option<String>,
            Option<i64>,
            Option<i64>,
        )> = tx
            .query_row(
                "SELECT from_provider, to_provider, project, created_at,
                        checkout_canon_key, checkout_requires_git, checkout_state,
                        rearmed_at_ns, rearm_after_rowid
                 FROM agent_messages
                 WHERE id = ?1 AND status = 'unread'",
                params![msg_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            msg_from,
            msg_to,
            msg_proj,
            msg_created_at,
            msg_ck,
            msg_rg,
            msg_cs,
            msg_rearmed_ns,
            msg_rearm_after_rowid,
        )) = msg_meta
        else {
            tx.rollback()?;
            return Ok(false);
        };
        let reply_dt = chrono::DateTime::parse_from_rfc3339(&reply_created_at)
            .ok()
            .map(|dt| dt.with_timezone(&Utc));
        let msg_dt = chrono::DateTime::parse_from_rfc3339(&msg_created_at)
            .ok()
            .map(|dt| dt.with_timezone(&Utc));
        if !Self::reply_passes_rearm_floor(
            msg_rearm_after_rowid,
            msg_rearmed_ns,
            Some(reply_rowid),
            reply_dt,
        ) {
            tx.rollback()?;
            return Ok(false);
        }
        if msg_proj.contains('/') || msg_proj.contains('\\') {
            let expected_pk = format!("path:{expected_sess_ck}");
            if !Self::message_checkout_matches_reply_conn(
                &tx,
                &msg_proj,
                msg_ck.as_deref(),
                msg_rg.map(|v| v != 0),
                msg_cs.as_deref(),
                &expected_pk,
            )? {
                tx.rollback()?;
                return Ok(false);
            }
        }
        if !peer_reply_matches_message(
            replier,
            recipient,
            &msg_from,
            &msg_to,
            reply_dt,
            msg_dt,
            true,
            Some(reply_id),
            Some(msg_id),
        ) {
            tx.rollback()?;
            return Ok(false);
        }
        // H42-03: Revalidate exact live `(msg_id, session_id, delivery_generation)` ownership in
        // `message_deliveries` so a superseded historical session can NEVER ack a mission owned
        // by a newer generation/session!
        let updated = tx.execute(
            "UPDATE agent_messages SET status = 'read'
             WHERE id = ?1 AND status = 'unread'
               AND EXISTS (
                   SELECT 1 FROM message_deliveries md
                   WHERE md.msg_id = ?1
                     AND md.session_id = ?2
                     AND md.delivery_generation = COALESCE(agent_messages.delivery_generation, 0)
               )",
            params![msg_id, session_id],
        )?;
        tx.commit()?;
        Ok(updated > 0)
    }

    #[cfg(test)]
    pub fn ack_replied_peer_messages_for_thread(
        &self,
        replier: &str,
        recipient: &str,
        project: &str,
        thread_id: Option<&str>,
    ) -> Result<usize> {
        self.ack_replied_peer_messages_for_thread_at(
            replier, recipient, project, thread_id, None, None,
        )
    }

    #[cfg(test)]
    pub fn ack_replied_peer_messages_for_thread_at(
        &self,
        replier: &str,
        recipient: &str,
        project: &str,
        thread_id: Option<&str>,
        reply_created_at: Option<&str>,
        reply_msg_id: Option<&str>,
    ) -> Result<usize> {
        self.ack_replied_peer_messages_for_thread_at_with_token(
            replier,
            recipient,
            project,
            thread_id,
            reply_created_at,
            reply_msg_id,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ack_replied_peer_messages_for_thread_at_with_token(
        &self,
        replier: &str,
        recipient: &str,
        project: &str,
        thread_id: Option<&str>,
        reply_created_at: Option<&str>,
        reply_msg_id: Option<&str>,
        session_claim_token: Option<&str>,
    ) -> Result<usize> {
        let Some(r_from) = canonical_peer_provider(replier) else {
            return Ok(0);
        };
        let Some(r_to) = canonical_peer_provider(recipient) else {
            return Ok(0);
        };
        if !matches!(r_from, "claude" | "codex" | "gemini" | "dashboard")
            || !matches!(r_to, "claude" | "codex" | "gemini" | "dashboard")
            || r_from == r_to
            || project.trim().is_empty()
        {
            return Ok(0);
        }
        let require_ts = reply_created_at.is_some();
        let reply_cutoff_dt = match reply_created_at {
            Some(ts) => match chrono::DateTime::parse_from_rfc3339(ts) {
                Ok(dt) => Some(dt.with_timezone(&Utc)),
                Err(_) => return Ok(0),
            },
            None => None,
        };

        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        // H38-04 + H39-03 + H40-02 + H41-03: Look up persisted rowid, checkout identity,
        // `checkout_state`, `session_outcome`, and `execution_verified` of the authorizing reply!
        #[allow(clippy::type_complexity)]
        let (reply_rowid_opt, reply_ck_opt, reply_rg_opt, reply_cs_opt, reply_outcome_opt, reply_exec_verified): (
            Option<i64>,
            Option<String>,
            Option<bool>,
            Option<String>,
            Option<AgentMessageOutcome>,
            bool,
        ) = if let Some(rid) = reply_msg_id.map(str::trim).filter(|s| !s.is_empty()) {
            tx.query_row(
                "SELECT rowid, checkout_canon_key, checkout_requires_git, checkout_state,
                        session_outcome, COALESCE(execution_verified, 0)
                 FROM agent_messages WHERE id = ?1",
                params![rid],
                |r| {
                    let rowid: i64 = r.get(0)?;
                    let ck: Option<String> = r.get(1)?;
                    let rg: Option<i64> = r.get(2)?;
                    let cs: Option<String> = r.get(3)?;
                    let so: Option<String> = r.get(4)?;
                    let ev: i64 = r.get(5)?;
                    Ok((
                        Some(rowid),
                        ck,
                        rg.map(|v| v != 0),
                        cs,
                        so.as_deref().and_then(AgentMessageOutcome::parse),
                        ev != 0,
                    ))
                },
            )
            .optional()?
            .unwrap_or((None, None, None, None, None, false))
        } else {
            (None, None, None, None, None, false)
        };

        match Self::classify_session_ack_scope_conn(
            &tx,
            r_from,
            project,
            reply_ck_opt.as_deref(),
            reply_rg_opt,
            reply_cs_opt.as_deref(),
            reply_outcome_opt,
            reply_exec_verified,
            session_claim_token,
            thread_id,
        )? {
            SessionAckScope::DeliveredIds(ids) => {
                // H41-01: When a collector-authenticated non-terminal reply supplied a valid
                // `session_claim_token`, persist `execution_verified = 1` on the reply row so
                // background sweep also treats it as collector-verified!
                if !reply_exec_verified && session_claim_token.map(str::trim).filter(|s| !s.is_empty()).is_some() {
                    if let Some(rid) = reply_msg_id.map(str::trim).filter(|s| !s.is_empty()) {
                        tx.execute(
                            "UPDATE agent_messages SET execution_verified = 1 WHERE id = ?1",
                            params![rid],
                        )?;
                    }
                }
                // L39-01: Propagate SQL errors via `?` instead of `.ok()`!
                let expected_sess_ck: Option<String> =
                    if let Some(tid) = thread_id.map(str::trim).filter(|s| !s.is_empty()) {
                        tx.query_row(
                            "SELECT checkout_canon_key FROM spawned_sessions WHERE id = ?1",
                            params![tid],
                            |r| r.get::<_, Option<String>>(0),
                        )
                        .optional()?
                        .flatten()
                        .filter(|s| !s.trim().is_empty())
                    } else {
                        None
                    };
                let mut updated = 0usize;
                for mid in &ids {
                    #[allow(clippy::type_complexity)]
                    let row_opt: Option<(
                        String,
                        String,
                        String,
                        String,
                        Option<String>,
                        Option<i64>,
                        Option<String>,
                        Option<i64>,
                        Option<i64>,
                    )> = tx
                        .query_row(
                            "SELECT from_provider, to_provider, project, created_at,
                                    checkout_canon_key, checkout_requires_git, checkout_state,
                                    rearmed_at_ns, rearm_after_rowid
                             FROM agent_messages
                             WHERE id = ?1 AND status = 'unread'",
                            params![mid],
                            |r| {
                                Ok((
                                    r.get(0)?,
                                    r.get(1)?,
                                    r.get(2)?,
                                    r.get(3)?,
                                    r.get(4)?,
                                    r.get(5)?,
                                    r.get(6)?,
                                    r.get(7)?,
                                    r.get(8)?,
                                ))
                            },
                        )
                        .optional()?;
                    if let Some((
                        msg_from,
                        msg_to,
                        msg_proj,
                        msg_created_at,
                        msg_ck,
                        msg_rg,
                        msg_cs,
                        msg_rearmed_ns,
                        msg_rearm_after_rowid,
                    )) = row_opt
                    {
                        if !Self::reply_passes_rearm_floor(
                            msg_rearm_after_rowid,
                            msg_rearmed_ns,
                            reply_rowid_opt,
                            reply_cutoff_dt,
                        ) {
                            continue;
                        }
                        if msg_proj.contains('/') || msg_proj.contains('\\') {
                            let Some(ref exp_ck) = expected_sess_ck else {
                                continue;
                            };
                            let exp_pk = format!("path:{exp_ck}");
                            if !Self::message_checkout_matches_reply_conn(
                                &tx,
                                &msg_proj,
                                msg_ck.as_deref(),
                                msg_rg.map(|v| v != 0),
                                msg_cs.as_deref(),
                                &exp_pk,
                            )? {
                                continue;
                            }
                        }
                        let msg_dt = chrono::DateTime::parse_from_rfc3339(&msg_created_at)
                            .ok()
                            .map(|dt| dt.with_timezone(&Utc));
                        if peer_reply_matches_message(
                            replier,
                            recipient,
                            &msg_from,
                            &msg_to,
                            reply_cutoff_dt,
                            msg_dt,
                            require_ts,
                            reply_msg_id,
                            Some(mid.as_str()),
                        ) {
                            // H42-03: Revalidate exact live `(msg_id, session_id, delivery_generation)`
                            // ownership in `message_deliveries` inside the final write transaction!
                            let owning_sid = thread_id.map(str::trim).unwrap_or("");
                            updated += tx.execute(
                                "UPDATE agent_messages SET status = 'read'
                                 WHERE id = ?1 AND status = 'unread'
                                   AND EXISTS (
                                       SELECT 1 FROM message_deliveries md
                                       WHERE md.msg_id = ?1
                                         AND md.session_id = ?2
                                         AND md.delivery_generation = COALESCE(agent_messages.delivery_generation, 0)
                                   )",
                                params![mid, owning_sid],
                            )?;
                        }
                    }
                }
                tx.commit()?;
                return Ok(updated);
            }
            SessionAckScope::SuppressFallback => {
                tx.rollback()?;
                return Ok(0);
            }
            SessionAckScope::ProjectFallback => {}
        }

        let Some(reply_pk) = Self::resolve_validated_reply_checkout_conn(
            &tx,
            project,
            reply_ck_opt.as_deref(),
            reply_rg_opt,
            reply_cs_opt.as_deref(),
        )?
        else {
            tx.rollback()?;
            return Ok(0);
        };
        // H41-02: ProjectFallback MUST NEVER consume messages reserved in `message_deliveries`!
        #[allow(clippy::type_complexity)]
        let candidates: Vec<(
            String,
            String,
            String,
            String,
            String,
            String,
            Option<String>,
            Option<i64>,
            Option<String>,
            Option<i64>,
            Option<i64>,
        )> = {
            let mut stmt = tx.prepare(
                "SELECT m.id, m.from_provider, m.to_provider, m.project, m.subject, m.created_at,
                        m.checkout_canon_key, m.checkout_requires_git, m.checkout_state,
                        m.rearmed_at_ns, m.rearm_after_rowid
                 FROM agent_messages m
                 WHERE m.status = 'unread'
                   AND NOT EXISTS (
                       SELECT 1 FROM message_deliveries md WHERE md.msg_id = m.id
                   )",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                        r.get(10)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };

        let mut updated = 0usize;
        for (
            mid,
            msg_from,
            msg_to,
            msg_proj,
            msg_subject,
            msg_created_at,
            msg_ck,
            msg_rg,
            msg_cs,
            msg_rearmed_ns,
            msg_rearm_after_rowid,
        ) in candidates
        {
            if crate::master_relay::is_synthetic_dispatch_subject(&msg_subject) {
                continue;
            }
            if !Self::reply_passes_rearm_floor(
                msg_rearm_after_rowid,
                msg_rearmed_ns,
                reply_rowid_opt,
                reply_cutoff_dt,
            ) {
                continue;
            }
            let msg_dt = chrono::DateTime::parse_from_rfc3339(&msg_created_at)
                .ok()
                .map(|dt| dt.with_timezone(&Utc));
            if !peer_reply_matches_message(
                replier,
                recipient,
                &msg_from,
                &msg_to,
                reply_cutoff_dt,
                msg_dt,
                require_ts,
                reply_msg_id,
                Some(mid.as_str()),
            ) {
                continue;
            }
            if Self::message_checkout_matches_reply_conn(
                &tx,
                &msg_proj,
                msg_ck.as_deref(),
                msg_rg.map(|v| v != 0),
                msg_cs.as_deref(),
                &reply_pk,
            )? {
                updated += tx.execute(
                    "UPDATE agent_messages SET status = 'read'
                     WHERE id = ?1 AND status = 'unread'
                       AND NOT EXISTS (SELECT 1 FROM message_deliveries md WHERE md.msg_id = ?1)",
                    params![mid],
                )?;
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    /// L35-02 + L36-01 + L37-01 + CL-L37-01 + L38-01: Atomically retires ONLY the exact persisted
    /// `spawn_notification_msg_id` row (zero LIKE `_` wildcard or case-folding!), with an exact
    /// case-sensitive single-row (`LIMIT 1`) `SUBSTR` prefix fallback ONLY for legacy pre-Cycle 38 rows!
    fn retire_spawn_notifications_tx(
        tx: &rusqlite::Transaction<'_>,
        session_id: &str,
    ) -> rusqlite::Result<usize> {
        let notif_id_opt: Option<String> = tx
            .query_row(
                "SELECT spawn_notification_msg_id FROM spawned_sessions WHERE id = ?1",
                params![session_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten()
            .filter(|s| !s.trim().is_empty());
        if let Some(notif_id) = notif_id_opt {
            return tx.execute(
                "UPDATE agent_messages
                 SET status = 'read'
                 WHERE id = ?1 AND status = 'unread'",
                params![notif_id],
            );
        }
        let exact_prefix = format!("[Spawn {session_id}] ");
        let prefix_chars = exact_prefix.chars().count() as i64;
        let target_id: Option<String> = tx
            .query_row(
                "SELECT id FROM agent_messages
                 WHERE thread_id = ?1
                   AND status = 'unread'
                   AND SUBSTR(subject, 1, ?3) = ?2
                 ORDER BY COALESCE(julianday(created_at), 0) ASC, created_at ASC, id ASC
                 LIMIT 1",
                params![session_id, exact_prefix, prefix_chars],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(tid) = target_id {
            tx.execute(
                "UPDATE agent_messages SET status = 'read' WHERE id = ?1 AND status = 'unread'",
                params![tid],
            )
        } else {
            Ok(0)
        }
    }

    /// M37-06 + H38-01 + H38-03 + H39-03 + CL-L38-03: Verifies inside `BEGIN IMMEDIATE` that EVERY
    /// message in a delivery batch:
    /// 1. Still exists with `status = 'unread'` and `checkout_state != 'unresolved_invalid'`
    /// 2. Has NO active/completed/uncertain row in durable `message_deliveries`
    /// 3. Matches the target session checkout (`target_canon_key`), validating persisted checkout
    ///    identity for path-addressed AND previously bound alias-addressed messages!
    fn all_delivered_messages_still_eligible_tx(
        tx: &rusqlite::Transaction<'_>,
        delivered_msg_ids: &[String],
        session_repo_path: &str,
        target_canon_key: &str,
    ) -> rusqlite::Result<bool> {
        let target_pk = format!("path:{target_canon_key}");
        for mid in delivered_msg_ids {
            let row_opt: Option<(String, String, Option<String>, Option<i64>, Option<String>)> = tx
                .query_row(
                    "SELECT status, project, checkout_canon_key, checkout_requires_git, checkout_state
                     FROM agent_messages WHERE id = ?1",
                    params![mid],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, Option<i64>>(3)?,
                            r.get::<_, Option<String>>(4)?,
                        ))
                    },
                )
                .optional()?;
            let Some((status, msg_proj, msg_ck, msg_rg, msg_cs)) = row_opt else {
                return Ok(false);
            };
            if status != "unread" || msg_cs.as_deref() == Some("unresolved_invalid") {
                return Ok(false);
            }
            // H38-03: Reject duplicate delivery of any message already tracked in `message_deliveries`!
            let already_delivered: Option<String> = tx
                .query_row(
                    "SELECT status FROM message_deliveries WHERE msg_id = ?1",
                    params![mid],
                    |r| r.get(0),
                )
                .optional()?;
            if already_delivered.is_some() {
                return Ok(false);
            }
            // H38-01 + H39-03: Enforce original message checkout evidence inside the dispatch tx!
            let msg_is_path = msg_proj.contains('/') || msg_proj.contains('\\');
            if msg_is_path {
                if !Self::message_checkout_matches_reply_conn(
                    tx,
                    &msg_proj,
                    msg_ck.as_deref(),
                    msg_rg.map(|v| v != 0),
                    msg_cs.as_deref(),
                    &target_pk,
                )? {
                    return Ok(false);
                }
            } else if let Some(bound_ck) = msg_ck.as_deref().filter(|s| !s.trim().is_empty()) {
                if bound_ck != target_canon_key
                    || !crate::config::validate_persisted_session_checkout(
                        session_repo_path,
                        Some(bound_ck),
                        msg_rg.map(|v| v != 0),
                    )
                {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn reserve_message_deliveries_tx(
        tx: &rusqlite::Transaction<'_>,
        session_id: &str,
        delivered_msg_ids: &[String],
        delivery_status: &str,
        target_canon_key: &str,
        requires_git: i64,
        ts: &str,
    ) -> rusqlite::Result<()> {
        let mut msg_gens: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
        for mid in delivered_msg_ids {
            if mid.trim().is_empty() {
                continue;
            }
            // M42-05: Bind reservation monotonically to `agent_messages.delivery_generation`!
            let cur_gen: i64 = tx
                .query_row(
                    "SELECT COALESCE(delivery_generation, 0) FROM agent_messages WHERE id = ?1",
                    params![mid],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            msg_gens.insert(mid.clone(), cur_gen);
            tx.execute(
                "INSERT INTO message_deliveries (msg_id, session_id, status, updated_at, delivery_generation)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![mid, session_id, delivery_status, ts, cur_gen],
            )?;
            // H38-01 + H39-03 + H31-01: Bind retryable alias-addressed OR reappeared
            // `pending_missing` messages, NEVER binding an `'unresolved_invalid'` path message!
            if !target_canon_key.is_empty() {
                tx.execute(
                    "UPDATE agent_messages
                     SET checkout_canon_key = ?2,
                         checkout_requires_git = ?3,
                         checkout_state = CASE
                             WHEN checkout_state = 'pending_missing' THEN 'resolved'
                             ELSE checkout_state
                         END
                     WHERE id = ?1
                       AND checkout_canon_key IS NULL
                       AND COALESCE(checkout_state, 'alias') != 'unresolved_invalid'",
                    params![mid, target_canon_key, requires_git],
                )?;
            }
        }
        if !msg_gens.is_empty() {
            let gens_json = serde_json::to_string(&msg_gens).unwrap_or_else(|_| "{}".into());
            tx.execute(
                "UPDATE spawned_sessions SET delivered_msg_generations = ?2 WHERE id = ?1",
                params![session_id, gens_json],
            )?;
        }
        Ok(())
    }

    fn set_message_deliveries_status_tx(
        tx: &rusqlite::Transaction<'_>,
        session_id: &str,
        delivery_status: &str,
        ts: &str,
    ) -> rusqlite::Result<()> {
        tx.execute(
            "UPDATE message_deliveries SET status = ?2, updated_at = ?3 WHERE session_id = ?1",
            params![session_id, delivery_status, ts],
        )?;
        Ok(())
    }

    fn release_message_deliveries_tx(
        tx: &rusqlite::Transaction<'_>,
        session_id: &str,
    ) -> rusqlite::Result<()> {
        tx.execute(
            "DELETE FROM message_deliveries WHERE session_id = ?1",
            params![session_id],
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub fn insert_spawned_session(&self, s: &SpawnedSession) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let delivered_json = serde_json::to_string(&s.delivered_msg_ids).unwrap_or_else(|_| "[]".into());
        let trusted: i64 = if s.delivery_trusted { 1 } else { 0 };
        let state_ts = s.started_at.as_deref().unwrap_or(&s.created_at);
        let created_at_ns = parse_rfc3339_utc_nanos(&s.created_at);
        let (checkout_ck, requires_git) = Self::snapshot_checkout_identity_lenient(&s.repo_path)
            .map_err(|e| anyhow!("{e}"))?;
        tx.execute(
            "INSERT INTO spawned_sessions (
                id, target_provider, requested_by, model, repo_path, project, title, prompt,
                mode, status, external_session_id, output_summary, error,
                created_at, started_at, finished_at, delivered_msg_ids, delivery_trusted,
                state_updated_at, checkout_canon_key, checkout_requires_git, created_at_ns
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22)",
            params![
                s.id,
                s.target_provider,
                s.requested_by,
                s.model,
                s.repo_path,
                s.project,
                s.title,
                s.prompt,
                s.mode,
                s.status,
                s.external_session_id,
                s.output_summary,
                s.error,
                s.created_at,
                s.started_at,
                s.finished_at,
                delivered_json,
                trusted,
                state_ts,
                checkout_ck,
                requires_git,
                created_at_ns
            ],
        )?;
        if s.delivery_trusted && !s.delivered_msg_ids.is_empty() {
            let d_status = match s.status.as_str() {
                "succeeded" => "completed",
                "failed" => "failed_after_handoff",
                _ => "active",
            };
            Self::reserve_message_deliveries_tx(
                &tx,
                &s.id,
                &s.delivered_msg_ids,
                d_status,
                &checkout_ck,
                requires_git,
                state_ts,
            )?;
        }
        Self::upsert_known_checkout_conn(&tx, &s.repo_path, Some(&s.project))?;
        tx.commit()?;
        Ok(())
    }

    pub fn insert_queued_session_with_notification_atomic(
        &self,
        s: &SpawnedSession,
        target_canon_key: &str,
        allow_parallel: bool,
        spawn_msg: &AgentMessage,
    ) -> Result<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (live_ck, is_git) = crate::config::snapshot_checkout_identity_strict(&s.repo_path)
            .map_err(|e| anyhow!("{e}"))?;
        if live_ck != target_canon_key {
            tx.rollback()?;
            return Err(anyhow!(
                "Identidade do checkout `{}` mudou durante a persistência (`{live_ck}` != `{target_canon_key}`).",
                s.repo_path
            ));
        }
        let requires_git: i64 = if is_git { 1 } else { 0 };
        if !allow_parallel {
            let prov_lower = s.target_provider.trim().to_ascii_lowercase();
            let existing_repos: Vec<(String, Option<String>)> = {
                let mut stmt = tx.prepare(
                    "SELECT repo_path, checkout_canon_key
                     FROM spawned_sessions
                     WHERE status IN ('queued', 'running', 'dispatched_to_app')
                       AND LOWER(target_provider) = ?1",
                )?;
                let rows = stmt
                    .query_map(params![prov_lower], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows
            };
            let has_conflict = existing_repos.iter().any(|(rp, stored_ck)| {
                let ck = stored_ck
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| crate::config::canonical_repo_key(rp));
                !ck.is_empty() && ck == live_ck
            });
            if has_conflict {
                tx.rollback()?;
                return Ok(false);
            }
        }
        if !s.delivered_msg_ids.is_empty()
            && !Self::all_delivered_messages_still_eligible_tx(
                &tx,
                &s.delivered_msg_ids,
                &s.repo_path,
                &live_ck,
            )?
        {
            tx.rollback()?;
            return Ok(false);
        }
        let delivered_json =
            serde_json::to_string(&s.delivered_msg_ids).unwrap_or_else(|_| "[]".into());
        let trusted: i64 = if s.delivery_trusted { 1 } else { 0 };
        let state_ts = s.started_at.as_deref().unwrap_or(&s.created_at);
        let sess_created_ns = parse_rfc3339_utc_nanos(&s.created_at);
        let msg_created_ns = parse_rfc3339_utc_nanos(&spawn_msg.created_at);
        tx.execute(
            "INSERT INTO spawned_sessions (
                id, target_provider, requested_by, model, repo_path, project, title, prompt,
                mode, status, external_session_id, output_summary, error,
                created_at, started_at, finished_at, delivered_msg_ids, delivery_trusted,
                state_updated_at, checkout_canon_key, checkout_requires_git,
                spawn_notification_msg_id, created_at_ns
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23)",
            params![
                s.id,
                s.target_provider,
                s.requested_by,
                s.model,
                s.repo_path,
                s.project,
                s.title,
                s.prompt,
                s.mode,
                s.status,
                s.external_session_id,
                s.output_summary,
                s.error,
                s.created_at,
                s.started_at,
                s.finished_at,
                delivered_json,
                trusted,
                state_ts,
                live_ck,
                requires_git,
                spawn_msg.id,
                sess_created_ns
            ],
        )?;
        if !s.delivered_msg_ids.is_empty() {
            Self::reserve_message_deliveries_tx(
                &tx,
                &s.id,
                &s.delivered_msg_ids,
                "active",
                &live_ck,
                requires_git,
                state_ts,
            )?;
        }
        let outcome_str = spawn_msg.session_outcome.map(|o| o.as_str());
        tx.execute(
            "INSERT INTO agent_messages (
                id, from_provider, to_provider, project, subject, body, thread_id,
                kind, session_outcome, status, created_at, checkout_canon_key,
                checkout_requires_git, checkout_state, created_at_ns, execution_verified
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,'resolved',?14,0)",
            params![
                spawn_msg.id,
                spawn_msg.from_provider,
                spawn_msg.to_provider,
                spawn_msg.project,
                spawn_msg.subject,
                spawn_msg.body,
                spawn_msg.thread_id,
                spawn_msg.kind.as_str(),
                outcome_str,
                spawn_msg.status,
                spawn_msg.created_at,
                live_ck,
                requires_git,
                msg_created_ns
            ],
        )?;
        Self::upsert_known_checkout_conn(&tx, &s.repo_path, Some(&s.project))?;
        tx.commit()?;
        Ok(true)
    }

    pub fn insert_spawned_session_validated(
        &self,
        s: &SpawnedSession,
        target_canon_key: &str,
        allow_parallel: bool,
    ) -> Result<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (live_ck, is_git) = crate::config::snapshot_checkout_identity_strict(&s.repo_path)
            .map_err(|e| anyhow!("{e}"))?;
        if live_ck != target_canon_key {
            tx.rollback()?;
            return Err(anyhow!(
                "Identidade do checkout `{}` mudou durante a persistência (`{live_ck}` != `{target_canon_key}`).",
                s.repo_path
            ));
        }
        let requires_git: i64 = if is_git { 1 } else { 0 };
        if !allow_parallel {
            let prov_lower = s.target_provider.trim().to_ascii_lowercase();
            let existing_repos: Vec<(String, Option<String>)> = {
                let mut stmt = tx.prepare(
                    "SELECT repo_path, checkout_canon_key
                     FROM spawned_sessions
                     WHERE status IN ('queued', 'running', 'dispatched_to_app')
                       AND LOWER(target_provider) = ?1",
                )?;
                let rows = stmt
                    .query_map(params![prov_lower], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows
            };
            let has_conflict = existing_repos.iter().any(|(rp, stored_ck)| {
                let ck = stored_ck
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| crate::config::canonical_repo_key(rp));
                !ck.is_empty() && ck == live_ck
            });
            if has_conflict {
                tx.rollback()?;
                return Ok(false);
            }
        }
        if !s.delivered_msg_ids.is_empty()
            && !Self::all_delivered_messages_still_eligible_tx(
                &tx,
                &s.delivered_msg_ids,
                &s.repo_path,
                &live_ck,
            )?
        {
            tx.rollback()?;
            return Ok(false);
        }
        let delivered_json = serde_json::to_string(&s.delivered_msg_ids).unwrap_or_else(|_| "[]".into());
        let trusted: i64 = if s.delivery_trusted { 1 } else { 0 };
        let state_ts = s.started_at.as_deref().unwrap_or(&s.created_at);
        let sess_created_ns = parse_rfc3339_utc_nanos(&s.created_at);
        tx.execute(
            "INSERT INTO spawned_sessions (
                id, target_provider, requested_by, model, repo_path, project, title, prompt,
                mode, status, external_session_id, output_summary, error,
                created_at, started_at, finished_at, delivered_msg_ids, delivery_trusted,
                state_updated_at, checkout_canon_key, checkout_requires_git, created_at_ns
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22)",
            params![
                s.id,
                s.target_provider,
                s.requested_by,
                s.model,
                s.repo_path,
                s.project,
                s.title,
                s.prompt,
                s.mode,
                s.status,
                s.external_session_id,
                s.output_summary,
                s.error,
                s.created_at,
                s.started_at,
                s.finished_at,
                delivered_json,
                trusted,
                state_ts,
                live_ck,
                requires_git,
                sess_created_ns
            ],
        )?;
        if !s.delivered_msg_ids.is_empty() {
            Self::reserve_message_deliveries_tx(
                &tx,
                &s.id,
                &s.delivered_msg_ids,
                "active",
                &live_ck,
                requires_git,
                state_ts,
            )?;
        }
        Self::upsert_known_checkout_conn(&tx, &s.repo_path, Some(&s.project))?;
        tx.commit()?;
        Ok(true)
    }

    #[cfg(test)]
    pub fn insert_spawned_session_if_no_active_conflict(
        &self,
        s: &SpawnedSession,
        target_canon_key: &str,
    ) -> Result<bool> {
        self.insert_spawned_session_validated(s, target_canon_key, false)
    }

    #[cfg(test)]
    pub fn update_spawned_session(&self, s: &SpawnedSession) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE spawned_sessions
             SET status = ?2, external_session_id = ?3, output_summary = ?4, error = ?5,
                 started_at = ?6, finished_at = ?7
             WHERE id = ?1",
            params![
                s.id,
                s.status,
                s.external_session_id,
                s.output_summary,
                s.error,
                s.started_at,
                s.finished_at
            ],
        )?;
        Ok(())
    }

    fn is_legal_session_transition(from: &str, to: &str) -> bool {
        match from {
            "queued" => matches!(to, "queued" | "dispatched_to_app" | "running" | "succeeded" | "failed"),
            "dispatched_to_app" => matches!(to, "dispatched_to_app" | "running" | "succeeded" | "failed"),
            "running" => matches!(to, "running" | "succeeded" | "failed"),
            // M32-05: Terminal states (`succeeded` | `failed`) are strictly immutable!
            "succeeded" | "failed" => false,
            _ => false,
        }
    }

    /// M33-01 + H40-04: Activates `delivery_trusted = 1` AND `execution_started = 1` ONLY after
    /// the owning autonomous process or local work order has confirmed launch!
    pub fn activate_session_delivery_trust(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE spawned_sessions
             SET delivery_trusted = 1, execution_started = 1
             WHERE id = ?1
               AND status IN ('queued', 'running', 'dispatched_to_app')",
            params![id],
        )?;
        Ok(rows > 0)
    }

    /// M33-01 + H38-03: Atomically marks a confirmed pre-launch failure as terminal `failed`,
    /// revokes delivery authority (`delivery_trusted = 0`, `delivered_msg_ids = '[]'`), AND
    /// deletes `message_deliveries` rows inside ONE `BEGIN IMMEDIATE` transaction so undelivered
    /// messages cleanly regain retry eligibility!
    pub fn fail_prelaunch_session_atomic(
        &self,
        id: &str,
        output_summary: Option<String>,
        error: Option<String>,
        now_iso: &str,
    ) -> std::result::Result<SpawnedSession, SessionTransitionError> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut cur: SpawnedSession = tx
            .query_row(
                "SELECT id, target_provider, requested_by, model, repo_path, project, title, prompt,
                        mode, status, external_session_id, output_summary, error,
                        created_at, started_at, finished_at, COALESCE(delivered_msg_ids, '[]'),
                        COALESCE(delivery_trusted, 0)
                 FROM spawned_sessions WHERE id = ?1",
                params![id],
                Self::row_to_spawned_session,
            )
            .optional()?
            .ok_or_else(|| SessionTransitionError::NotFound(id.to_string()))?;

        if !Self::is_legal_session_transition(&cur.status, "failed") {
            tx.rollback()?;
            return Err(SessionTransitionError::IllegalTransition {
                id: id.to_string(),
                from: cur.status,
                to: "failed".into(),
            });
        }
        cur.status = "failed".into();
        if let Some(out) = output_summary {
            cur.output_summary = Some(out);
        }
        if let Some(err) = error {
            cur.error = Some(err);
        }
        cur.finished_at = Some(now_iso.to_string());
        cur.delivered_msg_ids.clear();
        cur.delivery_trusted = false;

        tx.execute(
            "UPDATE spawned_sessions
             SET status = 'failed', output_summary = ?2, error = ?3, finished_at = ?4,
                 delivered_msg_ids = '[]', delivered_msg_generations = '{}', delivery_trusted = 0, state_updated_at = ?4,
                 claim_token = NULL, claim_expires_at = NULL
             WHERE id = ?1",
            params![cur.id, cur.output_summary, cur.error, cur.finished_at],
        )?;
        Self::release_message_deliveries_tx(&tx, &cur.id)?;
        let _ = Self::retire_spawn_notifications_tx(&tx, &cur.id)?;
        tx.commit()?;
        Ok(cur)
    }

    /// M33-03 + M34-01 + M34-04 + H38-04 + H38-03 + H39-04: Completes an active `antigravity_queue`
    /// session (`dispatched_to_app` | `running` ONLY — NEVER uncollected `queued`!) ONLY when:
    /// - Sent by a verified canonical peer provider on the matching both-sides validated checkout
    /// - Carries an EXPLICIT terminal `session_outcome` (`Succeeded` | `Failed`)
    /// - Proves execution ownership (`session_claim_token` matching the active collector's token,
    ///   OR `reply_execution_verified == true`, OR explicitly migrated `legacy_unclaimed == 1`)!
    /// Preserves `claim_token` on the terminal row so the owning collector's idempotent terminal
    /// `POST /ack` still reconciles cleanly!
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn complete_relay_session_on_verified_reply(
        &self,
        replier: &str,
        recipient: &str,
        project: &str,
        thread_id: &str,
        session_outcome: Option<AgentMessageOutcome>,
        summary: &str,
        reply_at_iso: &str,
    ) -> Result<bool> {
        self.complete_relay_session_on_verified_reply_with_checkout(
            replier,
            recipient,
            project,
            None,
            None,
            None,
            None,
            None,
            false,
            thread_id,
            session_outcome,
            summary,
            reply_at_iso,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn complete_relay_session_on_verified_reply_with_checkout(
        &self,
        replier: &str,
        recipient: &str,
        project: &str,
        reply_msg_id: Option<&str>,
        reply_ck_opt: Option<&str>,
        reply_rg_opt: Option<bool>,
        reply_state_opt: Option<&str>,
        session_claim_token: Option<&str>,
        reply_execution_verified: bool,
        thread_id: &str,
        session_outcome: Option<AgentMessageOutcome>,
        summary: &str,
        reply_at_iso: &str,
    ) -> Result<bool> {
        let terminal_status = match session_outcome {
            Some(AgentMessageOutcome::Succeeded) => "succeeded",
            Some(AgentMessageOutcome::Failed) => "failed",
            None | Some(AgentMessageOutcome::Progress) | Some(AgentMessageOutcome::Blocked) => {
                return Ok(false);
            }
        };
        let tid = thread_id.trim();
        if tid.is_empty() || !Self::is_session_shaped_thread_id(tid) {
            return Ok(false);
        }
        let Some(r_from) = canonical_peer_provider(replier) else {
            return Ok(false);
        };
        let Some(r_to) = canonical_peer_provider(recipient) else {
            return Ok(false);
        };
        if !matches!(r_from, "claude" | "codex" | "gemini")
            || !matches!(r_to, "claude" | "codex" | "gemini" | "dashboard")
            || r_from == r_to
        {
            return Ok(false);
        }
        let reply_is_path = project.contains('/') || project.contains('\\');
        if !reply_is_path {
            return Ok(false);
        }

        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (eff_reply_ck, eff_reply_rg, eff_reply_cs, db_exec_verified): (
            Option<String>,
            Option<bool>,
            Option<String>,
            bool,
        ) = if reply_ck_opt.is_some() || reply_rg_opt.is_some() || reply_state_opt.is_some() {
            (
                reply_ck_opt.map(String::from),
                reply_rg_opt,
                reply_state_opt.map(String::from),
                reply_execution_verified,
            )
        } else if let Some(rid) = reply_msg_id.map(str::trim).filter(|s| !s.is_empty()) {
            tx.query_row(
                "SELECT checkout_canon_key, checkout_requires_git, checkout_state, COALESCE(execution_verified, 0)
                 FROM agent_messages WHERE id = ?1",
                params![rid],
                |r| {
                    let ck: Option<String> = r.get(0)?;
                    let rg: Option<i64> = r.get(1)?;
                    let cs: Option<String> = r.get(2)?;
                    let ev: i64 = r.get(3)?;
                    Ok((ck, rg.map(|v| v != 0), cs, ev != 0))
                },
            )
            .optional()?
            .unwrap_or((None, None, None, reply_execution_verified))
        } else {
            (None, None, None, reply_execution_verified)
        };
        let Some(validated_reply_pk) = Self::resolve_validated_reply_checkout_conn(
            &tx,
            project,
            eff_reply_ck.as_deref(),
            eff_reply_rg,
            eff_reply_cs.as_deref(),
        )?
        else {
            tx.rollback()?;
            return Ok(false);
        };

        let Some((cur, cur_claim_tok, persisted_ck, req_git_i, legacy_unclaimed_i, legacy_unclaimed_verified_i)) = tx
            .query_row(
                "SELECT id, target_provider, requested_by, model, repo_path, project, title, prompt,
                        mode, status, external_session_id, output_summary, error,
                        created_at, started_at, finished_at, COALESCE(delivered_msg_ids, '[]'),
                        COALESCE(delivery_trusted, 0),
                        claim_token, checkout_canon_key, checkout_requires_git,
                        COALESCE(legacy_unclaimed, 0), COALESCE(legacy_unclaimed_verified, 0)
                 FROM spawned_sessions WHERE id = ?1",
                params![tid],
                |r| {
                    let s = Self::row_to_spawned_session(r)?;
                    let tok: Option<String> = r.get(18)?;
                    let ck: Option<String> = r.get(19)?;
                    let rg: Option<i64> = r.get(20)?;
                    let leg: i64 = r.get(21)?;
                    let leg_v: i64 = r.get(22)?;
                    Ok((s, tok, ck, rg, leg, leg_v))
                },
            )
            .optional()?
        else {
            tx.rollback()?;
            return Ok(false);
        };

        // H39-04: NEVER allow an inbox message to complete an uncollected `queued` session!
        if cur.mode != "antigravity_queue"
            || !matches!(cur.status.as_str(), "dispatched_to_app" | "running")
        {
            tx.rollback()?;
            return Ok(false);
        }
        // H39-04 + M39-06 + M41-05: Enforce verified execution ownership (requiring verified
        // pre-Cycle-38 provenance for tokenless legacy rows)!
        let cur_tok = cur_claim_tok.as_deref().map(str::trim).filter(|t| !t.is_empty());
        let provided_tok = session_claim_token.map(str::trim).filter(|t| !t.is_empty());
        let ownership_ok = match cur_tok {
            Some(expected) => provided_tok == Some(expected) || db_exec_verified,
            None => legacy_unclaimed_i != 0 && legacy_unclaimed_verified_i != 0 && provided_tok.is_none(),
        };
        if !ownership_ok {
            tx.rollback()?;
            return Ok(false);
        }
        if !crate::config::validate_persisted_session_checkout(
            &cur.repo_path,
            persisted_ck.as_deref(),
            req_git_i.map(|v| v != 0),
        ) {
            tx.rollback()?;
            return Ok(false);
        }
        let target_matches = canonical_peer_provider(&cur.target_provider) == Some(r_from);
        let requester_matches = cur.requested_by.trim().is_empty()
            || canonical_peer_provider(&cur.requested_by) == Some(r_to);
        let expected_sess_canon = persisted_ck.as_deref().unwrap_or("");
        let expected_path_pk = format!("path:{expected_sess_canon}");
        let checkout_matches =
            !expected_sess_canon.is_empty() && validated_reply_pk == expected_path_pk;
        let reply_not_older = match (
            chrono::DateTime::parse_from_rfc3339(reply_at_iso),
            chrono::DateTime::parse_from_rfc3339(&cur.created_at),
        ) {
            (Ok(r_dt), Ok(s_dt)) => r_dt >= s_dt,
            _ => false,
        };
        if !(target_matches && requester_matches && checkout_matches && reply_not_older) {
            tx.rollback()?;
            return Ok(false);
        }

        let clean_summary: String = summary.trim().chars().take(1800).collect();
        let out_summary = if clean_summary.is_empty() {
            cur.output_summary.clone()
        } else {
            Some(clean_summary.clone())
        };
        let err_val = if terminal_status == "failed" {
            Some(if clean_summary.is_empty() {
                "Sessão reportou falha via inbox.".to_string()
            } else {
                clean_summary
            })
        } else {
            None
        };
        // H39-04: Preserve owning `claim_token` on terminal inbox completion (clearing ONLY
        // `claim_expires_at = NULL`) so the owning collector's idempotent terminal `POST /ack`
        // STILL authenticates cleanly without failing!
        tx.execute(
            "UPDATE spawned_sessions
             SET status = ?2, output_summary = ?3, error = ?4, finished_at = ?5, state_updated_at = ?5,
                 claim_expires_at = NULL
             WHERE id = ?1",
            params![cur.id, terminal_status, out_summary, err_val, reply_at_iso],
        )?;
        if let Some(rid) = reply_msg_id.map(str::trim).filter(|s| !s.is_empty()) {
            tx.execute(
                "UPDATE agent_messages SET execution_verified = 1 WHERE id = ?1",
                params![rid],
            )?;
        }
        let delivery_final_status = if terminal_status == "succeeded" {
            "completed"
        } else {
            "failed_after_handoff"
        };
        Self::set_message_deliveries_status_tx(&tx, &cur.id, delivery_final_status, reply_at_iso)?;
        tx.commit()?;
        Ok(true)
    }

    /// M34-02 + M34-03 + M38-03 + H38-03 + H39-02: Evaluates stale timeout eligibility AND applies
    /// terminal `failed` transition inside ONE SQLite `BEGIN IMMEDIATE` transaction while:
    /// - Protecting `queued` rows holding an active unexpired collector claim
    /// - Releasing `message_deliveries` on uncollected `queued` expiry (retryable)
    /// - Marking `dispatched_to_app` timeouts WITHOUT confirmed `external_session_id` as
    ///   `'uncertain_timeout'` (separating uncertain outcomes from confirmed `'completed'` /
    ///   `'failed_after_handoff'`!)
    pub fn expire_stale_spawned_session_atomic(
        &self,
        id: &str,
        now_utc: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<ExpiredSpawnedSession>> {
        let now_iso = now_utc.to_rfc3339();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row_opt: Option<(
            String,
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        )> = tx
            .query_row(
                "SELECT mode, status, target_provider, repo_path, created_at, started_at,
                        state_updated_at, COALESCE(delivered_msg_ids, '[]'), checkout_canon_key,
                        claim_token, claim_expires_at, external_session_id
                 FROM spawned_sessions WHERE id = ?1",
                params![id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                        r.get(10)?,
                        r.get(11)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            mode,
            live_status,
            target_provider,
            _repo_path,
            created_at,
            started_at,
            state_updated_at,
            delivered_raw,
            persisted_ck,
            claim_tok_opt,
            claim_exp_opt,
            ext_id_opt,
        )) = row_opt
        else {
            tx.rollback()?;
            return Ok(None);
        };

        if live_status == "queued" {
            let has_active_claim = claim_tok_opt
                .as_deref()
                .map(|t| !t.trim().is_empty())
                .unwrap_or(false)
                && claim_exp_opt
                    .as_deref()
                    .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
                    .map(|exp| exp.with_timezone(&Utc) > now_utc)
                    .unwrap_or(false);
            if has_active_claim {
                tx.rollback()?;
                return Ok(None);
            }
        }

        let (max_age_secs, ref_ts, timeout_msg) = match live_status.as_str() {
            "running" => (
                1500i64,
                state_updated_at
                    .as_deref()
                    .or(started_at.as_deref())
                    .unwrap_or(created_at.as_str()),
                "Timeout proativo do Watchdog (>25m sem retorno).",
            ),
            "dispatched_to_app" => (
                2700i64,
                state_updated_at
                    .as_deref()
                    .or(started_at.as_deref())
                    .unwrap_or(created_at.as_str()),
                "Timeout proativo do Watchdog (>45m em `dispatched_to_app` sem conclusão).",
            ),
            "queued" => (
                3600i64,
                state_updated_at.as_deref().unwrap_or(created_at.as_str()),
                "Timeout proativo do Watchdog (>60m na fila sem coleta do Relay).",
            ),
            _ => {
                tx.rollback()?;
                return Ok(None);
            }
        };
        let age_secs = chrono::DateTime::parse_from_rfc3339(ref_ts)
            .map(|dt| (now_utc - dt.with_timezone(&chrono::Utc)).num_seconds())
            .unwrap_or(0);
        if age_secs <= max_age_secs {
            tx.rollback()?;
            return Ok(None);
        }

        let is_uncollected_queue = live_status == "queued";
        let revoked_msg_ids: Vec<String> = if is_uncollected_queue {
            serde_json::from_str(&delivered_raw).unwrap_or_default()
        } else {
            Vec::new()
        };

        if is_uncollected_queue {
            tx.execute(
                "UPDATE spawned_sessions
                 SET status = 'failed', error = ?2, finished_at = ?3, state_updated_at = ?3,
                     delivered_msg_ids = '[]', delivered_msg_generations = '{}', delivery_trusted = 0,
                     claim_token = NULL, claim_expires_at = NULL
                 WHERE id = ?1",
                params![id, timeout_msg, now_iso],
            )?;
            Self::release_message_deliveries_tx(&tx, id)?;
            let _ = Self::retire_spawn_notifications_tx(&tx, id)?;
        } else {
            let no_ext_id = ext_id_opt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none();
            let final_deliv_status = if live_status == "dispatched_to_app" && no_ext_id {
                "uncertain_timeout"
            } else {
                "failed_after_handoff"
            };
            tx.execute(
                "UPDATE spawned_sessions
                 SET status = 'failed', error = ?2, finished_at = ?3, state_updated_at = ?3,
                     claim_token = NULL, claim_expires_at = NULL
                 WHERE id = ?1",
                params![id, timeout_msg, now_iso],
            )?;
            Self::set_message_deliveries_status_tx(&tx, id, final_deliv_status, &now_iso)?;
        }
        tx.commit()?;
        let effective_ck = persisted_ck
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_default();
        Ok(Some(ExpiredSpawnedSession {
            id: id.to_string(),
            mode,
            prior_status: live_status,
            target_provider,
            checkout_canon_key: effective_ck,
            revoked_msg_ids,
        }))
    }

    /// M36-01 + M36-02 + M36-03 + H37-03 + M37-07 + H38-02 + H38-03 + CL-L38-05:
    /// Collection-specific transactional claim & validation returning collector-only `ClaimedDispatch`
    /// with a full 128-bit UUID `claim_token` (`clm_{32 hex}`), while keeping public `SpawnedSession`
    /// completely credential-free!
    pub fn collect_or_invalidate_queued_dispatch_atomic(
        &self,
        id: &str,
        now_iso: &str,
    ) -> Result<QueuedDispatchCheckResult> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row_opt = tx
            .query_row(
                "SELECT id, target_provider, requested_by, model, repo_path, project, title, prompt,
                        mode, status, external_session_id, output_summary, error,
                        created_at, started_at, finished_at, COALESCE(delivered_msg_ids, '[]'),
                        COALESCE(delivery_trusted, 0),
                        claim_token, checkout_canon_key, checkout_requires_git, claim_expires_at
                 FROM spawned_sessions WHERE id = ?1",
                params![id],
                |r| {
                    let s = Self::row_to_spawned_session(r)?;
                    let tok: Option<String> = r.get(18)?;
                    let ck: Option<String> = r.get(19)?;
                    let rg: Option<i64> = r.get(20)?;
                    let exp: Option<String> = r.get(21)?;
                    Ok((s, tok, ck, rg, exp))
                },
            )
            .optional()?;
        let Some((mut cur, cur_tok, persisted_ck, req_git_i, claim_exp_opt)) = row_opt else {
            tx.rollback()?;
            return Ok(QueuedDispatchCheckResult::NoLongerQueued);
        };
        if cur.status != "queued" {
            tx.rollback()?;
            return Ok(QueuedDispatchCheckResult::NoLongerQueued);
        }
        let now_dt = chrono::DateTime::parse_from_rfc3339(now_iso)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now());
        let actively_claimed = cur_tok.as_deref().map(|t| !t.trim().is_empty()).unwrap_or(false)
            && claim_exp_opt
                .as_deref()
                .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
                .map(|exp| exp.with_timezone(&Utc) > now_dt)
                .unwrap_or(false);
        if actively_claimed {
            tx.rollback()?;
            return Ok(QueuedDispatchCheckResult::AlreadyClaimed);
        }

        let valid = crate::config::validate_persisted_session_checkout(
            &cur.repo_path,
            persisted_ck.as_deref(),
            req_git_i.map(|v| v != 0),
        );
        if valid {
            // CL-L38-05: Full 128-bit UUID entropy for collector ownership token!
            let new_token = format!("clm_{}", Uuid::new_v4().simple());
            let exp_iso = (now_dt + chrono::Duration::seconds(90)).to_rfc3339();
            let claimed = tx.execute(
                "UPDATE spawned_sessions
                 SET claim_token = ?2, claim_expires_at = ?3
                 WHERE id = ?1 AND status = 'queued'",
                params![cur.id, new_token, exp_iso],
            )?;
            if claimed == 0 {
                tx.rollback()?;
                return Ok(QueuedDispatchCheckResult::NoLongerQueued);
            }
            tx.commit()?;
            return Ok(QueuedDispatchCheckResult::Valid(ClaimedDispatch {
                session: cur,
                claim_token: new_token,
            }));
        }

        let revoked_msg_ids = cur.delivered_msg_ids.clone();
        cur.status = "failed".into();
        cur.output_summary = Some(
            "Despacho cancelado: checkout ausente, unverifiable ou alterado antes da coleta.".into(),
        );
        cur.error = Some("Checkout invalidado antes da coleta do Relay.".into());
        cur.finished_at = Some(now_iso.to_string());
        cur.delivered_msg_ids.clear();
        cur.delivery_trusted = false;

        let changed = tx.execute(
            "UPDATE spawned_sessions
             SET status = 'failed', output_summary = ?2, error = ?3, finished_at = ?4,
                 state_updated_at = ?4, delivered_msg_ids = '[]', delivered_msg_generations = '{}', delivery_trusted = 0,
                 claim_token = NULL, claim_expires_at = NULL
             WHERE id = ?1 AND status = 'queued'",
            params![cur.id, cur.output_summary, cur.error, now_iso],
        )?;
        if changed == 0 {
            tx.rollback()?;
            return Ok(QueuedDispatchCheckResult::NoLongerQueued);
        }
        Self::release_message_deliveries_tx(&tx, &cur.id)?;
        let _ = Self::retire_spawn_notifications_tx(&tx, &cur.id)?;
        tx.commit()?;
        let effective_ck = persisted_ck
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_default();
        Ok(QueuedDispatchCheckResult::Invalidated {
            session: cur,
            checkout_canon_key: effective_ck,
            revoked_msg_ids,
        })
    }

    /// M32-05 + M33-02 + M34-02 + M34-03 + M36-03 + H37-02 + H37-03 + M37-07 + M38-01 + M38-02 + H38-03:
    /// Atomically validates execution ownership, exclusive Relay `claim_token` across ALL
    /// post-dispatch transitions (including `failed`!), single-normalized immutable
    /// `external_session_id` across ALL transitions, idempotent terminal retries, legacy pre-Cycle 38
    /// active-session reconciliation, persisted checkout identity, durable `message_deliveries`
    /// completion/revocation, and exact notification retirement!
    #[allow(clippy::too_many_arguments)]
    pub fn transition_spawned_session_with_revoked(
        &self,
        id: &str,
        next_status_raw: &str,
        external_session_id: Option<String>,
        output_summary: Option<String>,
        error: Option<String>,
        now_iso: &str,
        actor: SessionTransitionActor,
        claim_token: Option<&str>,
    ) -> std::result::Result<(SpawnedSession, Vec<String>, String), SessionTransitionError> {
        let next_status = next_status_raw.trim().to_ascii_lowercase();
        if !matches!(
            next_status.as_str(),
            "queued" | "dispatched_to_app" | "running" | "succeeded" | "failed"
        ) {
            return Err(SessionTransitionError::InvalidStatus(
                next_status_raw.to_string(),
            ));
        }
        // M38-01: Normalize optional `external_session_id` ONCE so whitespace-only values NEVER
        // clear or overwrite an already-established external conversation ID!
        let norm_ext_id: Option<String> = external_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);

        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        #[allow(clippy::type_complexity)]
        let (
            mut cur,
            cur_claim_tok,
            persisted_ck,
            req_git_i,
            claim_exp_opt,
            legacy_unclaimed_i,
            legacy_unclaimed_verified_i,
        ): (
            SpawnedSession,
            Option<String>,
            Option<String>,
            Option<i64>,
            Option<String>,
            i64,
            i64,
        ) = tx
            .query_row(
                "SELECT id, target_provider, requested_by, model, repo_path, project, title, prompt,
                        mode, status, external_session_id, output_summary, error,
                        created_at, started_at, finished_at, COALESCE(delivered_msg_ids, '[]'),
                        COALESCE(delivery_trusted, 0),
                        claim_token, checkout_canon_key, checkout_requires_git, claim_expires_at,
                        COALESCE(legacy_unclaimed, 0), COALESCE(legacy_unclaimed_verified, 0)
                 FROM spawned_sessions WHERE id = ?1",
                params![id],
                |r| {
                    let s = Self::row_to_spawned_session(r)?;
                    let tok: Option<String> = r.get(18)?;
                    let ck: Option<String> = r.get(19)?;
                    let rg: Option<i64> = r.get(20)?;
                    let exp: Option<String> = r.get(21)?;
                    let leg: i64 = r.get(22)?;
                    let leg_v: i64 = r.get(23)?;
                    Ok((s, tok, ck, rg, exp, leg, leg_v))
                },
            )
            .optional()?
            .ok_or_else(|| SessionTransitionError::NotFound(id.to_string()))?;

        if actor == SessionTransitionActor::ExternalRelay && cur.mode != "antigravity_queue" {
            tx.rollback()?;
            return Err(SessionTransitionError::ExternallyUnmanaged {
                id: id.to_string(),
                mode: cur.mode,
            });
        }

        // L39-02: ExternalRelay MUST NEVER submit `queued` (forbids `queued -> queued` from
        // setting `external_session_id` before execution authorization has been accepted!).
        if actor == SessionTransitionActor::ExternalRelay && next_status == "queued" {
            tx.rollback()?;
            return Err(SessionTransitionError::IllegalTransition {
                id: id.to_string(),
                from: cur.status,
                to: next_status,
            });
        }

        let effective_ck = persisted_ck
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("")
            .to_string();
        let cur_tok = cur_claim_tok.as_deref().map(str::trim).filter(|t| !t.is_empty());
        let provided_tok = claim_token.map(str::trim).filter(|t| !t.is_empty());

        // M38-01: Immutable `external_session_id` check applies uniformly across ALL transitions
        // (including `failed` and idempotent terminal retries!).
        if actor == SessionTransitionActor::ExternalRelay {
            if let (Some(existing), Some(attempted)) = (
                cur.external_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                norm_ext_id.as_deref(),
            ) {
                if existing != attempted {
                    tx.rollback()?;
                    return Err(SessionTransitionError::ExternalSessionConflict {
                        id: id.to_string(),
                        existing: existing.to_string(),
                        attempted: attempted.to_string(),
                    });
                }
            }
        }

        // M38-01 + H39-04: Idempotent terminal ACK retry after response loss OR after verified
        // inbox completion — ONLY when the SAME owning collector (`claim_token` matches retained
        // terminal token!) replays the exact SAME terminal status!
        if actor == SessionTransitionActor::ExternalRelay
            && matches!(cur.status.as_str(), "succeeded" | "failed")
            && cur.status == next_status
        {
            if cur_tok.is_some() && provided_tok == cur_tok {
                tx.rollback()?;
                return Ok((cur, Vec::new(), effective_ck));
            }
            tx.rollback()?;
            return Err(SessionTransitionError::IllegalTransition {
                id: id.to_string(),
                from: cur.status,
                to: next_status,
            });
        }

        if !Self::is_legal_session_transition(&cur.status, &next_status) {
            tx.rollback()?;
            return Err(SessionTransitionError::IllegalTransition {
                id: id.to_string(),
                from: cur.status,
                to: next_status,
            });
        }

        if actor == SessionTransitionActor::ExternalRelay {
            let now_dt = chrono::DateTime::parse_from_rfc3339(now_iso)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            let claim_unexpired = claim_exp_opt
                .as_deref()
                .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
                .map(|exp| exp.with_timezone(&Utc) > now_dt)
                .unwrap_or(false);
            let is_migrated_legacy =
                legacy_unclaimed_i != 0 && legacy_unclaimed_verified_i != 0 && cur_tok.is_none();

            if next_status != "failed" {
                // H37-02 + M39-06: Positive external Relay transitions verify persisted checkout
                // identity; genuinely migrated `legacy_unclaimed` rows missing historical checkout
                // columns get narrowly scoped evidence-based reconciliation on `succeeded` ONLY!
                let checkout_ok = if persisted_ck.as_deref().filter(|s| !s.trim().is_empty()).is_some()
                    && req_git_i.is_some()
                {
                    crate::config::validate_persisted_session_checkout(
                        &cur.repo_path,
                        persisted_ck.as_deref(),
                        req_git_i.map(|v| v != 0),
                    )
                } else if is_migrated_legacy && next_status == "succeeded" {
                    crate::config::snapshot_checkout_identity_strict(&cur.repo_path).is_ok()
                        && Self::legacy_path_checkout_intact_conn(&tx, &cur.repo_path)?
                } else {
                    false
                };
                if !checkout_ok {
                    tx.rollback()?;
                    return Err(SessionTransitionError::CheckoutInvalidated {
                        id: id.to_string(),
                        repo_path: cur.repo_path,
                    });
                }
            }

            // M38-01 + M38-02 + M39-06: Consistent collector ownership rules across ALL states:
            match cur.status.as_str() {
                "queued" => {
                    if next_status != "failed" {
                        let Some(expected_tok) = cur_tok else {
                            tx.rollback()?;
                            return Err(SessionTransitionError::ClaimConflict {
                                id: id.to_string(),
                                detail: "Sessão não foi coletada/reivindicada via dispatch-queue antes do ACK.".into(),
                            });
                        };
                        if provided_tok != Some(expected_tok) {
                            tx.rollback()?;
                            return Err(SessionTransitionError::ClaimConflict {
                                id: id.to_string(),
                                detail: "claim_token ausente ou divergente do coletor detentor da posse.".into(),
                            });
                        }
                        if !claim_unexpired {
                            tx.rollback()?;
                            return Err(SessionTransitionError::ClaimConflict {
                                id: id.to_string(),
                                detail: "claim_token expirado — colete novamente via dispatch-queue.".into(),
                            });
                        }
                    } else if let Some(expected_tok) = cur_tok {
                        if provided_tok != Some(expected_tok) {
                            tx.rollback()?;
                            return Err(SessionTransitionError::ClaimConflict {
                                id: id.to_string(),
                                detail: "claim_token ausente ou divergente do coletor detentor da posse.".into(),
                            });
                        }
                    }
                }
                "dispatched_to_app" | "running" => {
                    if let Some(expected_tok) = cur_tok {
                        if provided_tok != Some(expected_tok) {
                            tx.rollback()?;
                            return Err(SessionTransitionError::ClaimConflict {
                                id: id.to_string(),
                                detail: "claim_token ausente ou divergente do coletor detentor desta sessão ativa.".into(),
                            });
                        }
                    } else if is_migrated_legacy {
                        // M39-06: Exclusively allow explicitly migrated `legacy_unclaimed == 1` rows
                        // without a token, rejecting arbitrary tokens AND blocking non-terminal
                        // creation of new external IDs!
                        if provided_tok.is_some() {
                            tx.rollback()?;
                            return Err(SessionTransitionError::ClaimConflict {
                                id: id.to_string(),
                                detail: "Sessão legada pré-claim não aceita claim_token arbitrário.".into(),
                            });
                        }
                        if cur.external_session_id.is_none()
                            && norm_ext_id.is_some()
                            && next_status != "succeeded"
                        {
                            tx.rollback()?;
                            return Err(SessionTransitionError::ClaimConflict {
                                id: id.to_string(),
                                detail: "Sessão legada sem external_session_id só aceita novo ID no encerramento definitivo.".into(),
                            });
                        }
                    } else {
                        // M39-06: Non-legacy active row missing `claim_token` (corrupted ownership) -> REJECT!
                        tx.rollback()?;
                        return Err(SessionTransitionError::ClaimConflict {
                            id: id.to_string(),
                            detail: "Sessão ativa sem claim_token e sem proveniência legada de migração.".into(),
                        });
                    }
                }
                _ => {}
            }
        }

        let status_changed = cur.status != next_status;
        // H39-02: Separate confirmed pre-opening failure (queued -> failed OR dispatched_to_app with
        // NO confirmed external_session_id -> failed) from post-handoff terminal failure!
        let confirmed_undelivered_failure = next_status == "failed"
            && (cur.status == "queued"
                || (cur.status == "dispatched_to_app"
                    && cur
                        .external_session_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .is_none()
                    && norm_ext_id.is_none()));
        let leaving_queued_positively = cur.status == "queued"
            && matches!(next_status.as_str(), "dispatched_to_app" | "running");
        let is_terminal = matches!(next_status.as_str(), "succeeded" | "failed");
        let revoked_ids = if confirmed_undelivered_failure {
            let ids = cur.delivered_msg_ids.clone();
            cur.delivered_msg_ids.clear();
            cur.delivery_trusted = false;
            ids
        } else {
            Vec::new()
        };

        cur.status = next_status;
        if let Some(ext) = norm_ext_id {
            cur.external_session_id = Some(ext);
        }
        if let Some(out) = output_summary {
            cur.output_summary = Some(out);
        }
        if let Some(err) = error {
            cur.error = Some(err);
        }
        if is_terminal {
            cur.finished_at = Some(now_iso.to_string());
        } else if matches!(cur.status.as_str(), "running" | "dispatched_to_app")
            && cur.started_at.is_none()
        {
            cur.started_at = Some(now_iso.to_string());
        }

        if confirmed_undelivered_failure {
            let retained_tok = if actor == SessionTransitionActor::ExternalRelay {
                cur_tok.map(String::from)
            } else {
                None
            };
            tx.execute(
                "UPDATE spawned_sessions
                 SET status = ?2, external_session_id = ?3, output_summary = ?4, error = ?5,
                     started_at = ?6, finished_at = ?7,
                     delivered_msg_ids = '[]', delivered_msg_generations = '{}', delivery_trusted = 0, state_updated_at = ?8,
                     claim_token = ?9, claim_expires_at = NULL
                 WHERE id = ?1",
                params![
                    cur.id,
                    cur.status,
                    cur.external_session_id,
                    cur.output_summary,
                    cur.error,
                    cur.started_at,
                    cur.finished_at,
                    now_iso,
                    retained_tok
                ],
            )?;
            Self::release_message_deliveries_tx(&tx, &cur.id)?;
            let _ = Self::retire_spawn_notifications_tx(&tx, &cur.id)?;
        } else if is_terminal {
            let retained_tok = if actor == SessionTransitionActor::ExternalRelay {
                cur_tok.map(String::from)
            } else {
                None
            };
            let deliv_final = if cur.status == "succeeded" {
                "completed"
            } else {
                "failed_after_handoff"
            };
            tx.execute(
                "UPDATE spawned_sessions
                 SET status = ?2, external_session_id = ?3, output_summary = ?4, error = ?5,
                     started_at = ?6, finished_at = ?7, state_updated_at = ?8,
                     claim_token = ?9, claim_expires_at = NULL,
                     execution_started = 1
                 WHERE id = ?1",
                params![
                    cur.id,
                    cur.status,
                    cur.external_session_id,
                    cur.output_summary,
                    cur.error,
                    cur.started_at,
                    cur.finished_at,
                    now_iso,
                    retained_tok
                ],
            )?;
            Self::set_message_deliveries_status_tx(&tx, &cur.id, deliv_final, now_iso)?;
        } else if leaving_queued_positively {
            tx.execute(
                "UPDATE spawned_sessions
                 SET status = ?2, external_session_id = ?3, output_summary = ?4, error = ?5,
                     started_at = ?6, finished_at = ?7, state_updated_at = ?8,
                     claim_expires_at = NULL, execution_started = 1
                 WHERE id = ?1",
                params![
                    cur.id,
                    cur.status,
                    cur.external_session_id,
                    cur.output_summary,
                    cur.error,
                    cur.started_at,
                    cur.finished_at,
                    now_iso
                ],
            )?;
        } else if status_changed {
            tx.execute(
                "UPDATE spawned_sessions
                 SET status = ?2, external_session_id = ?3, output_summary = ?4, error = ?5,
                     started_at = ?6, finished_at = ?7, state_updated_at = ?8
                 WHERE id = ?1",
                params![
                    cur.id,
                    cur.status,
                    cur.external_session_id,
                    cur.output_summary,
                    cur.error,
                    cur.started_at,
                    cur.finished_at,
                    now_iso
                ],
            )?;
        } else {
            tx.execute(
                "UPDATE spawned_sessions
                 SET status = ?2, external_session_id = ?3, output_summary = ?4, error = ?5,
                     started_at = ?6, finished_at = ?7
                 WHERE id = ?1",
                params![
                    cur.id,
                    cur.status,
                    cur.external_session_id,
                    cur.output_summary,
                    cur.error,
                    cur.started_at,
                    cur.finished_at
                ],
            )?;
        }
        tx.commit()?;
        Ok((cur, revoked_ids, effective_ck))
    }

    pub fn transition_spawned_session_atomic(
        &self,
        id: &str,
        next_status_raw: &str,
        external_session_id: Option<String>,
        output_summary: Option<String>,
        error: Option<String>,
        now_iso: &str,
        actor: SessionTransitionActor,
    ) -> std::result::Result<SpawnedSession, SessionTransitionError> {
        self.transition_spawned_session_with_revoked(
            id,
            next_status_raw,
            external_session_id,
            output_summary,
            error,
            now_iso,
            actor,
            None,
        )
        .map(|(sess, _, _)| sess)
    }

    fn row_to_spawned_session(r: &rusqlite::Row<'_>) -> rusqlite::Result<SpawnedSession> {
        let delivered_raw: String = r.get(16)?;
        let delivered_msg_ids: Vec<String> = serde_json::from_str(&delivered_raw).unwrap_or_default();
        let trusted_i: i64 = r.get(17)?;
        Ok(SpawnedSession {
            id: r.get(0)?,
            target_provider: r.get(1)?,
            requested_by: r.get(2)?,
            model: r.get(3)?,
            repo_path: r.get(4)?,
            project: r.get(5)?,
            title: r.get(6)?,
            prompt: r.get(7)?,
            mode: r.get(8)?,
            status: r.get(9)?,
            external_session_id: r.get(10)?,
            output_summary: r.get(11)?,
            error: r.get(12)?,
            created_at: r.get(13)?,
            started_at: r.get(14)?,
            finished_at: r.get(15)?,
            delivered_msg_ids,
            delivery_trusted: trusted_i != 0,
        })
    }

    /// H38-02: Credential-free public session lookup (NEVER projects or serializes `claim_token`).
    pub fn get_spawned_session(&self, id: &str) -> Result<Option<SpawnedSession>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, target_provider, requested_by, model, repo_path, project, title, prompt,
                    mode, status, external_session_id, output_summary, error,
                    created_at, started_at, finished_at, COALESCE(delivered_msg_ids, '[]'),
                    COALESCE(delivery_trusted, 0)
             FROM spawned_sessions WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map(params![id], Self::row_to_spawned_session)?;
        Ok(rows.next().transpose()?)
    }

    /// H38-02 + M39-07 + CL-L38-02: Indexed credential-free recent session listing using
    /// `idx_spawned_sessions_created_ns` (ZERO full-table scan!).
    pub fn list_spawned_sessions(&self, limit: usize) -> Result<Vec<SpawnedSession>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, target_provider, requested_by, model, repo_path, project, title, prompt,
                    mode, status, external_session_id, output_summary, error,
                    created_at, started_at, finished_at, COALESCE(delivered_msg_ids, '[]'),
                    COALESCE(delivery_trusted, 0)
             FROM spawned_sessions
             ORDER BY created_at_ns DESC, id DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit as i64], Self::row_to_spawned_session)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// M30-06 + H38-02 + CL-L38-02: Queries ALL active (`queued` | `running` | `dispatched_to_app`)
    /// spawned sessions credential-free directly via SQLite index without completed-history caps!
    pub fn list_active_spawned_sessions(&self) -> Result<Vec<SpawnedSession>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, target_provider, requested_by, model, repo_path, project, title, prompt,
                    mode, status, external_session_id, output_summary, error,
                    created_at, started_at, finished_at, COALESCE(delivered_msg_ids, '[]'),
                    COALESCE(delivery_trusted, 0)
             FROM spawned_sessions
             WHERE status IN ('queued', 'running', 'dispatched_to_app')
             ORDER BY COALESCE(created_at_ns, 0) DESC, created_at DESC, id DESC",
        )?;
        let rows = stmt
            .query_map([], Self::row_to_spawned_session)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// M35-07 + H37-03 + H38-02 + M39-07: Lists claimable queued dispatches in strict UTC
    /// nanosecond FIFO order (`created_at_ns ASC, id ASC`), applying the EXACT same strict RFC3339
    /// claim-expiration rules as Rust (recovering BOTH wholly malformed strings AND non-RFC3339
    /// date-only strings like `"2099-01-01"` AND ordering sub-millisecond mixed offsets exact to
    /// the nanosecond!).
    pub fn list_queued_dispatches_with_expected_keys(
        &self,
        provider: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(SpawnedSession, Option<String>)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock().unwrap();
        let now_dt = Utc::now();
        let pf = provider
            .and_then(canonical_peer_provider)
            .map(String::from)
            .or_else(|| {
                provider
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty() && s != "all")
            });
        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<(
            SpawnedSession,
            Option<String>,
            Option<String>,
            Option<String>,
        )> {
            let sess = Self::row_to_spawned_session(r)?;
            let ck: Option<String> = r.get(18)?;
            let ctok: Option<String> = r.get(19)?;
            let cexp: Option<String> = r.get(20)?;
            Ok((sess, ck, ctok, cexp))
        };
        let raw_rows: Vec<(SpawnedSession, Option<String>, Option<String>, Option<String>)> =
            if let Some(p) = pf {
                let mut stmt = conn.prepare(
                    "SELECT id, target_provider, requested_by, model, repo_path, project, title, prompt,
                            mode, status, external_session_id, output_summary, error,
                            created_at, started_at, finished_at, COALESCE(delivered_msg_ids, '[]'),
                            COALESCE(delivery_trusted, 0), checkout_canon_key, claim_token, claim_expires_at
                     FROM spawned_sessions
                     WHERE status = 'queued' AND LOWER(target_provider) = ?1
                     ORDER BY COALESCE(created_at_ns, 0) ASC, id ASC",
                )?;
                stmt.query_map(params![p], map_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            } else {
                let mut stmt = conn.prepare(
                    "SELECT id, target_provider, requested_by, model, repo_path, project, title, prompt,
                            mode, status, external_session_id, output_summary, error,
                            created_at, started_at, finished_at, COALESCE(delivered_msg_ids, '[]'),
                            COALESCE(delivery_trusted, 0), checkout_canon_key, claim_token, claim_expires_at
                     FROM spawned_sessions
                     WHERE status = 'queued'
                     ORDER BY COALESCE(created_at_ns, 0) ASC, id ASC",
                )?;
                stmt.query_map([], map_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
        // M39-07: Enforce strict Rust RFC3339 expiration check (identical to collect/timeout!)
        // AND exact nanosecond UTC sort (even if raw SQL updated `created_at` directly!).
        let mut eligible: Vec<(i64, SpawnedSession, Option<String>)> = raw_rows
            .into_iter()
            .filter(|(_, _, ctok, cexp)| {
                let has_tok = ctok.as_deref().map(|t| !t.trim().is_empty()).unwrap_or(false);
                if !has_tok {
                    return true;
                }
                let still_valid = cexp
                    .as_deref()
                    .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts.trim()).ok())
                    .map(|exp| exp.with_timezone(&Utc) > now_dt)
                    .unwrap_or(false);
                !still_valid
            })
            .map(|(sess, ck, _, _)| {
                let ts_ns = parse_rfc3339_utc_nanos(&sess.created_at).unwrap_or(0);
                (ts_ns, sess, ck)
            })
            .collect();
        eligible.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.created_at.cmp(&b.1.created_at))
                .then_with(|| a.1.id.cmp(&b.1.id))
        });
        Ok(eligible
            .into_iter()
            .take(limit)
            .map(|(_, s, ck)| (s, ck))
            .collect())
    }

    /// H38-02 + M39-07 + Operational non-claiming peek: Read-only observational view of queued
    /// dispatches returning credential-free `SpawnedSession` rows in exact nanosecond FIFO order!
    pub fn list_queued_dispatches_peek(
        &self,
        provider: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SpawnedSession>> {
        let conn = self.conn.lock().unwrap();
        let pf = provider
            .and_then(canonical_peer_provider)
            .map(String::from)
            .or_else(|| {
                provider
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty() && s != "all")
            });
        let rows: Vec<SpawnedSession> = if let Some(p) = pf {
            let mut stmt = conn.prepare(
                "SELECT id, target_provider, requested_by, model, repo_path, project, title, prompt,
                        mode, status, external_session_id, output_summary, error,
                        created_at, started_at, finished_at, COALESCE(delivered_msg_ids, '[]'),
                        COALESCE(delivery_trusted, 0)
                 FROM spawned_sessions
                 WHERE status = 'queued' AND LOWER(target_provider) = ?1
                 ORDER BY COALESCE(created_at_ns, 0) ASC, created_at ASC, id ASC
                 LIMIT ?2",
            )?;
            stmt.query_map(params![p, limit as i64], Self::row_to_spawned_session)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, target_provider, requested_by, model, repo_path, project, title, prompt,
                        mode, status, external_session_id, output_summary, error,
                        created_at, started_at, finished_at, COALESCE(delivered_msg_ids, '[]'),
                        COALESCE(delivery_trusted, 0)
                 FROM spawned_sessions
                 WHERE status = 'queued'
                 ORDER BY COALESCE(created_at_ns, 0) ASC, created_at ASC, id ASC
                 LIMIT ?1",
            )?;
            stmt.query_map(params![limit as i64], Self::row_to_spawned_session)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(rows)
    }

    #[cfg(test)]
    pub fn list_queued_dispatches(&self, provider: Option<&str>, limit: usize) -> Result<Vec<SpawnedSession>> {
        Ok(self
            .list_queued_dispatches_with_expected_keys(provider, limit)?
            .into_iter()
            .map(|(s, _)| s)
            .collect())
    }

    pub fn insert_mission(&self, m: &Mission) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO missions (id, title, objective, repo_path, status, created_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![m.id, m.title, m.objective, m.repo_path, m.status, m.created_at, m.updated_at],
        )?;
        Ok(())
    }

    pub fn update_mission_status(&self, id: &str, status: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE missions SET status = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, status, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn delete_mission(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("DELETE FROM missions WHERE id = ?1", params![id])? > 0)
    }

    pub fn list_missions(&self, limit: usize) -> Result<Vec<Mission>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, objective, repo_path, status, created_at, updated_at
             FROM missions ORDER BY updated_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(Mission {
                id: r.get(0)?,
                title: r.get(1)?,
                objective: r.get(2)?,
                repo_path: r.get(3)?,
                status: r.get(4)?,
                created_at: r.get(5)?,
                updated_at: r.get(6)?,
            })
        })?;
        Ok(rows.filter_map(|x| x.ok()).collect())
    }

    pub fn insert_mission_node(&self, n: &MissionNode) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO mission_nodes (
                id, mission_id, title, spec, files_hint, verify_cmd, assigned_engine,
                depends_on, status, work_order_id, output_summary, position_idx, created_at, updated_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            params![
                n.id,
                n.mission_id,
                n.title,
                n.spec,
                serde_json::to_string(&n.files_hint)?,
                n.verify_cmd,
                n.assigned_engine,
                serde_json::to_string(&n.depends_on)?,
                n.status,
                n.work_order_id,
                n.output_summary,
                n.position_idx,
                n.created_at,
                n.updated_at
            ],
        )?;
        Ok(())
    }

    pub fn update_mission_node(&self, n: &MissionNode) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE mission_nodes SET
                status=?2, work_order_id=?3, output_summary=?4, assigned_engine=?5, updated_at=?6
             WHERE id=?1",
            params![
                n.id,
                n.status,
                n.work_order_id,
                n.output_summary,
                n.assigned_engine,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }

    pub fn list_mission_nodes(&self, mission_id: &str) -> Result<Vec<MissionNode>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, mission_id, title, spec, files_hint, verify_cmd, assigned_engine,
                    depends_on, status, work_order_id, output_summary, position_idx, created_at, updated_at
             FROM mission_nodes WHERE mission_id = ?1 ORDER BY position_idx ASC, created_at ASC",
        )?;
        let rows = stmt.query_map(params![mission_id], |r| {
            let fh: String = r.get(4)?;
            let dep: String = r.get(7)?;
            Ok(MissionNode {
                id: r.get(0)?,
                mission_id: r.get(1)?,
                title: r.get(2)?,
                spec: r.get(3)?,
                files_hint: serde_json::from_str(&fh).unwrap_or_default(),
                verify_cmd: r.get(5)?,
                assigned_engine: r.get(6)?,
                depends_on: serde_json::from_str(&dep).unwrap_or_default(),
                status: r.get(8)?,
                work_order_id: r.get(9)?,
                output_summary: r.get(10)?,
                position_idx: r.get(11)?,
                created_at: r.get(12)?,
                updated_at: r.get(13)?,
            })
        })?;
        Ok(rows.filter_map(|x| x.ok()).collect())
    }

    pub fn filter_savings_stats(&self, days: u32) -> Result<(i64, i64)> {
        let cutoff = (Utc::now() - chrono::Duration::days(days as i64)).to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let (cnt, saved): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(tokens_saved), 0) FROM events WHERE kind = 'cli_filter' AND created_at >= ?1",
            params![cutoff],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((cnt, saved))
    }

    // ---------- MISSION TEMPLATES (PARTITURAS) ----------

    pub fn list_mission_templates(&self) -> Result<Vec<MissionTemplate>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, description, category, built_in, steps_json, created_at
             FROM mission_templates ORDER BY built_in DESC, created_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            let raw_steps: String = r.get(5)?;
            Ok(MissionTemplate {
                id: r.get(0)?,
                name: r.get(1)?,
                description: r.get(2)?,
                category: r.get(3)?,
                built_in: r.get::<_, i64>(4)? != 0,
                steps: serde_json::from_str(&raw_steps).unwrap_or_default(),
                created_at: r.get(6)?,
            })
        })?;
        Ok(rows.filter_map(|x| x.ok()).collect())
    }

    pub fn upsert_mission_template(&self, tpl: &MissionTemplate) -> Result<()> {
        let steps_json = serde_json::to_string(&tpl.steps)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO mission_templates (id, name, description, category, built_in, steps_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               description = excluded.description,
               category = excluded.category,
               steps_json = excluded.steps_json",
            params![
                tpl.id,
                tpl.name,
                tpl.description,
                tpl.category,
                if tpl.built_in { 1 } else { 0 },
                steps_json,
                tpl.created_at
            ],
        )?;
        Ok(())
    }

    pub fn delete_mission_template(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "DELETE FROM mission_templates WHERE id = ?1 AND built_in = 0",
            params![id],
        )?;
        Ok(changed > 0)
    }

    // ---------- SESSION SUMMARIES CACHE (AGORA HUMAN TITLES) ----------

    pub fn get_session_summary(&self, cache_key: &str) -> Result<Option<SessionSummaryRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT cache_key, source_sig, human_title, human_status, model_used, updated_at
             FROM session_summaries WHERE cache_key = ?1",
        )?;
        let mut rows = stmt.query_map(params![cache_key], |r| {
            Ok(SessionSummaryRow {
                cache_key: r.get(0)?,
                source_sig: r.get(1)?,
                human_title: r.get(2)?,
                human_status: r.get(3)?,
                model_used: r.get(4)?,
                updated_at: r.get(5)?,
            })
        })?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    #[allow(dead_code)]
    pub fn upsert_session_summary(&self, row: &SessionSummaryRow) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO session_summaries (cache_key, source_sig, human_title, human_status, model_used, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(cache_key) DO UPDATE SET
               source_sig = excluded.source_sig,
               human_title = excluded.human_title,
               human_status = excluded.human_status,
               model_used = excluded.model_used,
               updated_at = excluded.updated_at",
            params![
                row.cache_key,
                row.source_sig,
                row.human_title,
                row.human_status,
                row.model_used,
                row.updated_at
            ],
        )?;
        Ok(())
    }

    // ---------- CONTEXT-MODE SQLITE FTS5 SANDBOX ----------

    pub fn stash_context_blob(&self, label: &str, raw_text: &str) -> Result<(String, usize, i64)> {
        let blob_id = format!("ctx_{}", &Uuid::new_v4().simple().to_string()[..10]);
        let now = Utc::now().to_rfc3339();
        let raw_chars = raw_text.len() as i64;

        // Chunk into ~1200-char line-aligned windows for surgical FTS5 recall
        let mut chunks: Vec<String> = Vec::new();
        let mut cur = String::new();
        for (line_no, line) in raw_text.lines().enumerate() {
            let entry = format!("{}: {}\n", line_no + 1, line);
            if cur.len() + entry.len() > 1200 && !cur.is_empty() {
                chunks.push(std::mem::take(&mut cur));
            }
            if entry.len() > 1200 {
                let truncated: String = entry.chars().take(1200).collect();
                chunks.push(truncated);
            } else {
                cur.push_str(&entry);
            }
        }
        if !cur.is_empty() {
            chunks.push(cur);
        }
        if chunks.is_empty() {
            chunks.push(raw_text.chars().take(1200).collect());
        }

        let chunk_count = chunks.len();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO context_blobs (id, label, raw_chars, chunk_count, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![blob_id, label, raw_chars, chunk_count as i64, now],
        )?;
        for (idx, body) in chunks.iter().enumerate() {
            conn.execute(
                "INSERT INTO context_blobs_fts (blob_id, chunk_idx, body) VALUES (?1, ?2, ?3)",
                params![blob_id, idx as i64, body],
            )?;
        }
        Ok((blob_id, chunk_count, raw_chars))
    }

    pub fn search_context_blob(
        &self,
        blob_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<ContextBlobHit>> {
        let conn = self.conn.lock().unwrap();
        let clean_q: String = query
            .split_whitespace()
            .map(|w| {
                let t: String = w.chars().filter(|c| c.is_alphanumeric() || *c == '_').collect();
                t
            })
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .join(" OR ");

        let lim = limit.clamp(1, 12) as i64;
        if !clean_q.is_empty() {
            let mut stmt = conn.prepare(
                "SELECT chunk_idx, body FROM context_blobs_fts
                 WHERE blob_id = ?1 AND context_blobs_fts MATCH ?2
                 ORDER BY rank LIMIT ?3",
            )?;
            if let Ok(rows) = stmt.query_map(params![blob_id, clean_q, lim], |r| {
                Ok(ContextBlobHit {
                    chunk_idx: r.get(0)?,
                    snippet: r.get(1)?,
                })
            }) {
                let hits: Vec<ContextBlobHit> = rows.filter_map(|x| x.ok()).collect();
                if !hits.is_empty() {
                    return Ok(hits);
                }
            }
        }
        // Fallback LIKE search if FTS query syntax had punctuation
        let like = format!("%{}%", query.trim());
        let mut stmt = conn.prepare(
            "SELECT chunk_idx, body FROM context_blobs_fts
             WHERE blob_id = ?1 AND body LIKE ?2
             ORDER BY chunk_idx ASC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![blob_id, like, lim], |r| {
            Ok(ContextBlobHit {
                chunk_idx: r.get(0)?,
                snippet: r.get(1)?,
            })
        })?;
        Ok(rows.filter_map(|x| x.ok()).collect())
    }

    pub fn context_blob_stats(&self) -> Result<(i64, i64)> {
        let conn = self.conn.lock().unwrap();
        let (cnt, raw): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(raw_chars), 0) FROM context_blobs",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((cnt, raw / 4))
    }

    pub fn context_blob_stats_since(&self, since_iso: &str) -> Result<(i64, i64)> {
        let conn = self.conn.lock().unwrap();
        let (cnt, raw): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(raw_chars), 0) FROM context_blobs WHERE created_at >= ?1",
            params![since_iso],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((cnt, raw / 4))
    }

    /// Actual realized tokens saved by the Local GPU Context Compressor (`events.kind = 'context_compress'`).
    pub fn context_compress_savings_since(&self, since_iso: &str) -> Result<(i64, i64)> {
        let conn = self.conn.lock().unwrap();
        let (cnt, saved): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(tokens_saved), 0) FROM events WHERE kind = 'context_compress' AND created_at >= ?1",
            params![since_iso],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((cnt, saved.max(0)))
    }

    /// Tokens saved by background Shadow Copilot (`shadow_review`, `shadow_digest`, `shadow_test_draft`)
    /// and Shared Brain / Handoffs / Automations / MCP Gateway (`mcp_call`, `handoff`, `task_run`, `mcp_gateway`)
    /// since `since_iso`, grouped by UTC calendar day for exact daily chart reconciliation.
    /// Disjoint from `offload`, `cli_filter`, `context_compress`, and `context_blobs` (zero double-counting).
    pub fn shadow_and_shared_savings_since(&self, since_iso: &str) -> Result<(i64, i64, Vec<(String, i64, i64)>)> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT substr(created_at, 1, 10) AS day,
                    COALESCE(SUM(CASE WHEN kind IN ('shadow_review','shadow_digest','shadow_test_draft') THEN tokens_saved ELSE 0 END), 0) AS shadow_tok,
                    COALESCE(SUM(CASE WHEN kind IN ('mcp_call','handoff','task_run','mcp_gateway') THEN tokens_saved ELSE 0 END), 0) AS shared_tok
             FROM events
             WHERE created_at >= ?1
               AND tokens_saved > 0
               AND kind IN ('shadow_review','shadow_digest','shadow_test_draft','mcp_call','handoff','task_run','mcp_gateway')
             GROUP BY substr(created_at, 1, 10)",
        )?;
        let rows = stmt
            .query_map(params![since_iso], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?.max(0),
                    r.get::<_, i64>(2)?.max(0),
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut total_shadow = 0i64;
        let mut total_shared = 0i64;
        for (_, sh, sb) in &rows {
            total_shadow += *sh;
            total_shared += *sb;
        }
        Ok((total_shadow, total_shared, rows))
    }

    // ---------- INGESTED SESSIONS (PASSIVE AUTO-MEM / LLM WIKI) ----------

    pub fn is_session_ingested(&self, session_key: &str, last_active_at: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT last_active_at FROM ingested_sessions WHERE session_key = ?1",
            params![session_key],
            |r| r.get::<_, String>(0),
        )
        .map(|prev| prev == last_active_at)
        .unwrap_or(false)
    }

    pub fn mark_session_ingested(
        &self,
        session_key: &str,
        provider: &str,
        project: &str,
        last_active_at: &str,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO ingested_sessions (session_key, provider, project, last_active_at, ingested_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(session_key) DO UPDATE SET
               last_active_at = excluded.last_active_at,
               ingested_at = excluded.ingested_at",
            params![session_key, provider, project, last_active_at, now],
        )?;
        Ok(())
    }

    // ---------- EXECUTIVE REVIEW CARDS (DRIVER -> REVIEWER) ----------

    pub fn insert_review_card(&self, card: &ReviewCard) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO review_cards
             (id, project, repo_path, source_kind, source_ref, reviewer_engine, verdict, headline_pt, changes_json, risks_json, files_changed, lines_added, lines_removed, approved, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                card.id,
                card.project,
                card.repo_path,
                card.source_kind,
                card.source_ref,
                card.reviewer_engine,
                card.verdict,
                card.headline_pt,
                serde_json::to_string(&card.changes_pt)?,
                serde_json::to_string(&card.risks_pt)?,
                card.files_changed,
                card.lines_added,
                card.lines_removed,
                if card.approved { 1 } else { 0 },
                card.created_at
            ],
        )?;
        Ok(())
    }

    pub fn list_review_cards(&self, project: Option<&str>, limit: usize) -> Result<Vec<ReviewCard>> {
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        let sql = if project.is_some() {
            "SELECT id, project, repo_path, source_kind, source_ref, reviewer_engine, verdict, headline_pt, changes_json, risks_json, files_changed, lines_added, lines_removed, approved, created_at
             FROM review_cards WHERE LOWER(project) = LOWER(?1) ORDER BY created_at DESC LIMIT ?2"
        } else {
            "SELECT id, project, repo_path, source_kind, source_ref, reviewer_engine, verdict, headline_pt, changes_json, risks_json, files_changed, lines_added, lines_removed, approved, created_at
             FROM review_cards ORDER BY created_at DESC LIMIT ?1"
        };
        let mut stmt = conn.prepare(sql)?;
        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<ReviewCard> {
            let c_json: String = r.get(8)?;
            let r_json: String = r.get(9)?;
            Ok(ReviewCard {
                id: r.get(0)?,
                project: r.get(1)?,
                repo_path: r.get(2)?,
                source_kind: r.get(3)?,
                source_ref: r.get(4)?,
                reviewer_engine: r.get(5)?,
                verdict: r.get(6)?,
                headline_pt: r.get(7)?,
                changes_pt: serde_json::from_str(&c_json).unwrap_or_default(),
                risks_pt: serde_json::from_str(&r_json).unwrap_or_default(),
                files_changed: r.get(10)?,
                lines_added: r.get(11)?,
                lines_removed: r.get(12)?,
                approved: r.get::<_, i64>(13)? != 0,
                created_at: r.get(14)?,
            })
        };
        if let Some(p) = project {
            let rows = stmt.query_map(params![p, limit as i64], map_row)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let rows = stmt.query_map(params![limit as i64], map_row)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn list_unresolved_review_cards(&self, limit: usize) -> Result<Vec<ReviewCard>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, project, repo_path, source_kind, source_ref, reviewer_engine, verdict, headline_pt, changes_json, risks_json, files_changed, lines_added, lines_removed, approved, created_at
             FROM review_cards
             WHERE approved = 0 AND verdict != 'safe'
             ORDER BY CASE verdict WHEN 'blocker' THEN 0 ELSE 1 END, created_at DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            let c_json: String = r.get(8)?;
            let r_json: String = r.get(9)?;
            Ok(ReviewCard {
                id: r.get(0)?,
                project: r.get(1)?,
                repo_path: r.get(2)?,
                source_kind: r.get(3)?,
                source_ref: r.get(4)?,
                reviewer_engine: r.get(5)?,
                verdict: r.get(6)?,
                headline_pt: r.get(7)?,
                changes_pt: serde_json::from_str(&c_json).unwrap_or_default(),
                risks_pt: serde_json::from_str(&r_json).unwrap_or_default(),
                files_changed: r.get(10)?,
                lines_added: r.get(11)?,
                lines_removed: r.get(12)?,
                approved: r.get::<_, i64>(13)? != 0,
                created_at: r.get(14)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_review_cards_since(&self, since_iso: &str, limit: usize) -> Result<Vec<ReviewCard>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, project, repo_path, source_kind, source_ref, reviewer_engine, verdict, headline_pt, changes_json, risks_json, files_changed, lines_added, lines_removed, approved, created_at
             FROM review_cards
             WHERE created_at >= ?1
             ORDER BY created_at DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![since_iso, limit as i64], |r| {
            let c_json: String = r.get(8)?;
            let r_json: String = r.get(9)?;
            Ok(ReviewCard {
                id: r.get(0)?,
                project: r.get(1)?,
                repo_path: r.get(2)?,
                source_kind: r.get(3)?,
                source_ref: r.get(4)?,
                reviewer_engine: r.get(5)?,
                verdict: r.get(6)?,
                headline_pt: r.get(7)?,
                changes_pt: serde_json::from_str(&c_json).unwrap_or_default(),
                risks_pt: serde_json::from_str(&r_json).unwrap_or_default(),
                files_changed: r.get(10)?,
                lines_added: r.get(11)?,
                lines_removed: r.get(12)?,
                approved: r.get::<_, i64>(13)? != 0,
                created_at: r.get(14)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn approve_review_card(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute("UPDATE review_cards SET approved = 1 WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }

    // ---------- ARENA (CUSTOM LOCAL MODEL BENCHMARK LAB) ----------

    pub fn list_arena_tasks(&self) -> Result<Vec<ArenaTaskRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, suite, title, category, prompt, must_contain_json, must_not_contain_json,
                    require_json, max_words, weight, enabled, is_builtin, curated_by, created_at, updated_at, local_only
             FROM arena_tasks
             ORDER BY is_builtin ASC, suite ASC, created_at ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let mc_raw: String = r.get(5)?;
                let mnc_raw: String = r.get(6)?;
                Ok(ArenaTaskRow {
                    id: r.get(0)?,
                    suite: r.get(1)?,
                    title: r.get(2)?,
                    category: r.get(3)?,
                    prompt: r.get(4)?,
                    must_contain: serde_json::from_str(&mc_raw).unwrap_or_default(),
                    must_not_contain: serde_json::from_str(&mnc_raw).unwrap_or_default(),
                    require_json: r.get::<_, i64>(7)? != 0,
                    max_words: r.get::<_, Option<i64>>(8)?.map(|v| v as u32),
                    weight: (r.get::<_, i64>(9)?).clamp(1, 3) as u8,
                    enabled: r.get::<_, i64>(10)? != 0,
                    is_builtin: r.get::<_, i64>(11)? != 0,
                    curated_by: r.get(12)?,
                    created_at: r.get(13)?,
                    updated_at: r.get(14)?,
                    local_only: r.get::<_, i64>(15).unwrap_or(0) != 0,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn upsert_arena_task(&self, t: &ArenaTaskRow) -> Result<()> {
        let _ = self.upsert_arena_task_returning(t)?;
        Ok(())
    }

    /// C20-H01 + C20-M03 + C20-L01: Canonicalizes `id`, rejects ambiguous collisions against
    /// existing uncanonicalized padded IDs, preserves sticky `local_only` (even for migrated rows),
    /// and returns the ACTUAL persisted row from SQLite!
    pub fn upsert_arena_task_returning(&self, t: &ArenaTaskRow) -> Result<ArenaTaskRow> {
        let canon_id = t.id.trim();
        if canon_id.is_empty() {
            return Err(anyhow!("ID de tarefa Arena vazio."));
        }
        let conn = self.conn.lock().unwrap();
        let collision: Option<String> = conn
            .query_row(
                "SELECT id FROM arena_tasks WHERE TRIM(id) = ?1 AND id != ?1 LIMIT 1",
                params![canon_id],
                |r| r.get(0),
            )
            .ok();
        if let Some(existing_raw) = collision {
            return Err(anyhow!(
                "Conflito ambíguo de ID de tarefa Arena para `{canon_id}` (registro existente: `{existing_raw}`)."
            ));
        }
        Self::upsert_arena_task_conn(&conn, t, canon_id, t.local_only)?;
        Self::get_arena_task_by_id_conn(&conn, canon_id)
    }

    /// C21-M02: Atomically upserts an append-mode Arena batch inside `BEGIN IMMEDIATE`, rejecting
    /// duplicate canonical IDs within the batch AND collisions against uncanonicalized padded IDs
    /// so partial curations can NEVER commit!
    pub fn upsert_arena_tasks_batch_returning(
        &self,
        rows: &[ArenaTaskRow],
    ) -> Result<Vec<ArenaTaskRow>> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let res = (|| -> Result<Vec<ArenaTaskRow>> {
            let mut batch_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut normalized: Vec<(String, &ArenaTaskRow)> = Vec::with_capacity(rows.len());
            for row in rows {
                let canon_id = row.id.trim().to_string();
                if canon_id.is_empty() {
                    return Err(anyhow!("ID de tarefa Arena vazio."));
                }
                if !batch_ids.insert(canon_id.clone()) {
                    return Err(anyhow!(
                        "Conflito ambíguo de ID duplicado no lote Arena: `{canon_id}`."
                    ));
                }
                let collision: Option<String> = conn
                    .query_row(
                        "SELECT id FROM arena_tasks WHERE TRIM(id) = ?1 AND id != ?1 LIMIT 1",
                        params![canon_id],
                        |r| r.get(0),
                    )
                    .ok();
                if let Some(existing_raw) = collision {
                    return Err(anyhow!(
                        "Conflito ambíguo de ID de tarefa Arena para `{canon_id}` (registro existente: `{existing_raw}`)."
                    ));
                }
                normalized.push((canon_id, row));
            }
            let mut saved = Vec::with_capacity(normalized.len());
            for (canon_id, row) in normalized {
                Self::upsert_arena_task_conn(&conn, row, &canon_id, row.local_only)?;
                saved.push(Self::get_arena_task_by_id_conn(&conn, &canon_id)?);
            }
            Ok(saved)
        })();
        match res {
            Ok(saved) => {
                conn.execute_batch("COMMIT;")?;
                Ok(saved)
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(e)
            }
        }
    }

    /// C20-H01 + C20-M03: Atomically replaces the `personal` suite inside `BEGIN IMMEDIATE` while
    /// preserving sticky `local_only` flags on any reused canonical IDs and rejecting collisions!
    pub fn replace_personal_arena_tasks(&self, rows: &[ArenaTaskRow]) -> Result<Vec<ArenaTaskRow>> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let res = (|| -> Result<Vec<ArenaTaskRow>> {
            let mut protected_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT TRIM(id) FROM arena_tasks
                     WHERE local_only = 1
                        OR LOWER(TRIM(suite)) = 'personal'
                        OR LOWER(TRIM(curated_by)) IN ('repo_dna', 'replay', 'local', 'ai_codesign', 'frontier', 'claude', 'codex', 'gemini')
                        OR (is_builtin = 0 AND LOWER(TRIM(curated_by)) NOT IN ('builtin', 'user'))",
                )?;
                let ids = stmt.query_map([], |r| r.get::<_, String>(0))?;
                for id in ids {
                    protected_ids.insert(id?);
                }
            }
            let mut batch_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut normalized: Vec<(String, &ArenaTaskRow)> = Vec::with_capacity(rows.len());
            for row in rows {
                let canon_id = row.id.trim().to_string();
                if canon_id.is_empty() {
                    return Err(anyhow!("ID de tarefa Arena vazio."));
                }
                if !batch_ids.insert(canon_id.clone()) {
                    return Err(anyhow!(
                        "Conflito ambíguo de ID duplicado na suite pessoal: `{canon_id}`."
                    ));
                }
                let collision: Option<String> = conn
                    .query_row(
                        "SELECT id FROM arena_tasks WHERE TRIM(id) = ?1 AND id != ?1 LIMIT 1",
                        params![canon_id],
                        |r| r.get(0),
                    )
                    .ok();
                if let Some(existing_raw) = collision {
                    return Err(anyhow!(
                        "Conflito ambíguo de ID de tarefa Arena para `{canon_id}` (registro existente: `{existing_raw}`)."
                    ));
                }
                normalized.push((canon_id, row));
            }
            conn.execute("DELETE FROM arena_tasks WHERE LOWER(TRIM(suite)) = 'personal'", [])?;
            let mut saved = Vec::with_capacity(normalized.len());
            for (canon_id, row) in normalized {
                let sticky_flag = row.local_only || protected_ids.contains(&canon_id);
                Self::upsert_arena_task_conn(&conn, row, &canon_id, sticky_flag)?;
                saved.push(Self::get_arena_task_by_id_conn(&conn, &canon_id)?);
            }
            Ok(saved)
        })();
        match res {
            Ok(saved) => {
                conn.execute_batch("COMMIT;")?;
                Ok(saved)
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(e)
            }
        }
    }

    fn upsert_arena_task_conn(
        conn: &Connection,
        t: &ArenaTaskRow,
        canon_id: &str,
        force_local_only: bool,
    ) -> Result<()> {
        let row_sensitive = force_local_only
            || t.suite.trim().eq_ignore_ascii_case("personal")
            || matches!(
                t.curated_by.trim().to_ascii_lowercase().as_str(),
                "repo_dna" | "replay" | "local" | "ai_codesign" | "frontier" | "claude" | "codex" | "gemini"
            )
            || (!t.is_builtin
                && !matches!(t.curated_by.trim().to_ascii_lowercase().as_str(), "builtin" | "user"));
        conn.execute(
            "INSERT INTO arena_tasks (
                id, suite, title, category, prompt, must_contain_json, must_not_contain_json,
                require_json, max_words, weight, enabled, is_builtin, curated_by, local_only, created_at, updated_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)
             ON CONFLICT(id) DO UPDATE SET
                suite=excluded.suite, title=excluded.title, category=excluded.category,
                prompt=excluded.prompt, must_contain_json=excluded.must_contain_json,
                must_not_contain_json=excluded.must_not_contain_json,
                require_json=excluded.require_json, max_words=excluded.max_words,
                weight=excluded.weight, enabled=excluded.enabled,
                curated_by=excluded.curated_by,
                local_only=MAX(
                    arena_tasks.local_only,
                    excluded.local_only,
                    CASE
                        WHEN LOWER(TRIM(arena_tasks.suite)) = 'personal'
                          OR LOWER(TRIM(arena_tasks.curated_by)) IN ('repo_dna', 'replay', 'local', 'ai_codesign', 'frontier', 'claude', 'codex', 'gemini')
                          OR (arena_tasks.is_builtin = 0 AND LOWER(TRIM(arena_tasks.curated_by)) NOT IN ('builtin', 'user'))
                        THEN 1 ELSE 0
                    END
                ),
                updated_at=excluded.updated_at",
            params![
                canon_id,
                t.suite,
                t.title,
                t.category,
                t.prompt,
                serde_json::to_string(&t.must_contain)?,
                serde_json::to_string(&t.must_not_contain)?,
                if t.require_json { 1 } else { 0 },
                t.max_words.map(|v| v as i64),
                t.weight as i64,
                if t.enabled { 1 } else { 0 },
                if t.is_builtin { 1 } else { 0 },
                t.curated_by,
                if row_sensitive { 1 } else { 0 },
                t.created_at,
                t.updated_at,
            ],
        )?;
        Ok(())
    }

    fn get_arena_task_by_id_conn(conn: &Connection, id: &str) -> Result<ArenaTaskRow> {
        let row = conn.query_row(
            "SELECT id, suite, title, category, prompt, must_contain_json, must_not_contain_json,
                    require_json, max_words, weight, enabled, is_builtin, curated_by, created_at, updated_at, local_only
             FROM arena_tasks WHERE id = ?1",
            params![id],
            |r| {
                let mc_raw: String = r.get(5)?;
                let mnc_raw: String = r.get(6)?;
                Ok(ArenaTaskRow {
                    id: r.get(0)?,
                    suite: r.get(1)?,
                    title: r.get(2)?,
                    category: r.get(3)?,
                    prompt: r.get(4)?,
                    must_contain: serde_json::from_str(&mc_raw).unwrap_or_default(),
                    must_not_contain: serde_json::from_str(&mnc_raw).unwrap_or_default(),
                    require_json: r.get::<_, i64>(7)? != 0,
                    max_words: r.get::<_, Option<i64>>(8)?.map(|v| v as u32),
                    weight: (r.get::<_, i64>(9)?).clamp(1, 3) as u8,
                    enabled: r.get::<_, i64>(10)? != 0,
                    is_builtin: r.get::<_, i64>(11)? != 0,
                    curated_by: r.get(12)?,
                    created_at: r.get(13)?,
                    updated_at: r.get(14)?,
                    local_only: r.get::<_, i64>(15).unwrap_or(0) != 0,
                })
            },
        )?;
        Ok(row)
    }

    pub fn delete_arena_task(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute("DELETE FROM arena_tasks WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }

    pub fn insert_arena_run(
        &self,
        id: &str,
        suite: &str,
        winner_model: Option<&str>,
        summary_pt: &str,
        payload_json: &str,
        created_at: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO arena_runs (id, suite, winner_model, summary_pt, payload_json, created_at)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![id, suite, winner_model, summary_pt, payload_json, created_at],
        )?;
        Ok(())
    }

    pub fn get_arena_run(&self, id: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT payload_json FROM arena_runs WHERE id = ?1",
            [id],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(Into::into)
    }

    /// C12-M10: Atomic SQLite `BEGIN IMMEDIATE` read-modify-write for `arena_runs.payload_json`
    /// so concurrent blind votes and judge verdicts merge strictly onto the latest persisted row
    /// instead of clobbering each other with stale pre-inference snapshots!
    pub fn update_arena_run_payload_txn<T, F>(&self, id: &str, mutate: F) -> Result<T>
    where
        F: FnOnce(&str) -> Result<(String, T)>,
    {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current_raw: String = tx
            .query_row(
                "SELECT payload_json FROM arena_runs WHERE id = ?1",
                [id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("Execução Arena `{id}` não encontrada."))?;
        let (next_json, output) = mutate(&current_raw)?;
        tx.execute(
            "UPDATE arena_runs SET payload_json = ?1 WHERE id = ?2",
            params![next_json, id],
        )?;
        tx.commit()?;
        Ok(output)
    }

    pub fn list_arena_runs(&self, limit: usize) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT payload_json FROM arena_runs ORDER BY created_at DESC LIMIT ?1",
        )?;
        let rows = stmt
            .query_map([limit as i64], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // ---------- ADAPTIVE ECONOMICS (v5.8.0) ----------

    pub fn get_adaptive_profile(
        &self,
        provider: &str,
        local_model: &str,
    ) -> Result<Option<AdaptiveProfileRow>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT provider, local_model, current_level, sweet_spot_level, probe_level,
                    manual_override_level, consecutive_wins, consecutive_losses, probe_wins,
                    total_runs, total_net_roi_usd, last_transition_reason, cooldown_until, updated_at
             FROM adaptive_profiles WHERE provider = ?1 AND local_model = ?2",
            params![provider, local_model],
            map_adaptive_profile_row,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn upsert_adaptive_profile(&self, row: &AdaptiveProfileRow) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO adaptive_profiles (
                provider, local_model, current_level, sweet_spot_level, probe_level,
                manual_override_level, consecutive_wins, consecutive_losses, probe_wins,
                total_runs, total_net_roi_usd, last_transition_reason, cooldown_until, updated_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)
             ON CONFLICT(provider, local_model) DO UPDATE SET
                current_level = excluded.current_level,
                sweet_spot_level = excluded.sweet_spot_level,
                probe_level = excluded.probe_level,
                manual_override_level = excluded.manual_override_level,
                consecutive_wins = excluded.consecutive_wins,
                consecutive_losses = excluded.consecutive_losses,
                probe_wins = excluded.probe_wins,
                total_runs = excluded.total_runs,
                total_net_roi_usd = excluded.total_net_roi_usd,
                last_transition_reason = excluded.last_transition_reason,
                cooldown_until = excluded.cooldown_until,
                updated_at = excluded.updated_at",
            params![
                row.provider,
                row.local_model,
                row.current_level as i64,
                row.sweet_spot_level.map(|v| v as i64),
                row.probe_level.map(|v| v as i64),
                row.manual_override_level.map(|v| v as i64),
                row.consecutive_wins,
                row.consecutive_losses,
                row.probe_wins,
                row.total_runs,
                row.total_net_roi_usd,
                row.last_transition_reason,
                row.cooldown_until,
                row.updated_at,
            ],
        )?;
        Ok(())
    }

    /// Atomically opens an `L1` idle recovery probe ONLY if the row is still at `L0` with no active
    /// probe, no manual override, and an expired/absent cooldown — never overwriting concurrent manual edits.
    pub fn try_open_idle_recovery_probe_atomic(
        &self,
        provider: &str,
        local_model: &str,
        reason: &str,
        now_rfc3339: &str,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE adaptive_profiles
             SET probe_level = 1,
                 probe_wins = 0,
                 last_transition_reason = ?3,
                 updated_at = ?4
             WHERE provider = ?1
               AND local_model = ?2
               AND current_level = 0
               AND probe_level IS NULL
               AND manual_override_level IS NULL
               AND (cooldown_until IS NULL OR cooldown_until <= ?4)",
            params![provider, local_model, reason, now_rfc3339],
        )?;
        Ok(rows > 0)
    }

    pub fn list_adaptive_profiles(&self) -> Result<Vec<AdaptiveProfileRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT provider, local_model, current_level, sweet_spot_level, probe_level,
                    manual_override_level, consecutive_wins, consecutive_losses, probe_wins,
                    total_runs, total_net_roi_usd, last_transition_reason, cooldown_until, updated_at
             FROM adaptive_profiles ORDER BY total_runs DESC, provider ASC",
        )?;
        let rows = stmt
            .query_map([], map_adaptive_profile_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn upsert_adaptive_trajectory(&self, row: &AdaptiveTrajectoryRow) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let files_json = serde_json::to_string(&row.files).unwrap_or_else(|_| "[]".to_string());
        conn.execute(
            "INSERT INTO adaptive_trajectory (
                id, work_order_id, provider, local_model, level, task_category, repo_path,
                files_json, files_count, spec_chars, duration_ms, quality_score, verify_passed,
                applied, first_pass_ok, rework_detected, rework_reason,
                gross_saved_usd, spec_review_cost_usd, rework_cost_usd, energy_cost_usd,
                net_roi_usd, system_load_level, gpu_util_pct, ram_used_pct, cpu_load_pct, created_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27)
             ON CONFLICT(work_order_id) DO UPDATE SET
                level = excluded.level,
                quality_score = CASE
                    WHEN adaptive_trajectory.rework_detected = 1 AND excluded.rework_detected = 0
                        THEN adaptive_trajectory.quality_score
                    WHEN adaptive_trajectory.rework_detected = 1 AND excluded.rework_detected = 1
                        THEN MIN(adaptive_trajectory.quality_score, excluded.quality_score)
                    ELSE excluded.quality_score
                END,
                verify_passed = excluded.verify_passed,
                applied = MAX(adaptive_trajectory.applied, excluded.applied),
                first_pass_ok = CASE
                    WHEN adaptive_trajectory.rework_detected = 1 THEN 0
                    ELSE excluded.first_pass_ok
                END,
                rework_detected = MAX(adaptive_trajectory.rework_detected, excluded.rework_detected),
                rework_reason = CASE
                    WHEN adaptive_trajectory.rework_detected = 1 AND excluded.rework_detected = 0
                        THEN adaptive_trajectory.rework_reason
                    ELSE COALESCE(excluded.rework_reason, adaptive_trajectory.rework_reason)
                END,
                gross_saved_usd = CASE
                    WHEN adaptive_trajectory.rework_detected = 1 AND excluded.rework_detected = 0
                        THEN adaptive_trajectory.gross_saved_usd
                    ELSE excluded.gross_saved_usd
                END,
                spec_review_cost_usd = CASE
                    WHEN adaptive_trajectory.rework_detected = 1 AND excluded.rework_detected = 0
                        THEN adaptive_trajectory.spec_review_cost_usd
                    ELSE excluded.spec_review_cost_usd
                END,
                rework_cost_usd = CASE
                    WHEN adaptive_trajectory.rework_detected = 1 AND excluded.rework_detected = 0
                        THEN adaptive_trajectory.rework_cost_usd
                    ELSE excluded.rework_cost_usd
                END,
                energy_cost_usd = CASE
                    WHEN adaptive_trajectory.rework_detected = 1 AND excluded.rework_detected = 0
                        THEN adaptive_trajectory.energy_cost_usd
                    ELSE excluded.energy_cost_usd
                END,
                net_roi_usd = CASE
                    WHEN adaptive_trajectory.rework_detected = 1 AND excluded.rework_detected = 0
                        THEN adaptive_trajectory.net_roi_usd
                    ELSE excluded.net_roi_usd
                END",
            params![
                row.id,
                row.work_order_id,
                row.provider,
                row.local_model,
                row.level as i64,
                row.task_category,
                row.repo_path,
                files_json,
                row.files_count as i64,
                row.spec_chars as i64,
                row.duration_ms,
                row.quality_score,
                row.verify_passed.map(|b| if b { 1i64 } else { 0i64 }),
                if row.applied { 1i64 } else { 0i64 },
                if row.first_pass_ok { 1i64 } else { 0i64 },
                if row.rework_detected { 1i64 } else { 0i64 },
                row.rework_reason,
                row.gross_saved_usd,
                row.spec_review_cost_usd,
                row.rework_cost_usd,
                row.energy_cost_usd,
                row.net_roi_usd,
                row.system_load_level,
                row.gpu_util_pct.map(|v| v as i64),
                row.ram_used_pct as i64,
                row.cpu_load_pct as i64,
                row.created_at,
            ],
        )?;
        Ok(())
    }

    pub fn get_adaptive_trajectory_by_wo(
        &self,
        work_order_id: &str,
    ) -> Result<Option<AdaptiveTrajectoryRow>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, work_order_id, provider, local_model, level, task_category, repo_path,
                    files_json, files_count, spec_chars, duration_ms, quality_score, verify_passed,
                    applied, first_pass_ok, rework_detected, rework_reason,
                    gross_saved_usd, spec_review_cost_usd, rework_cost_usd, energy_cost_usd,
                    net_roi_usd, system_load_level, gpu_util_pct, ram_used_pct, cpu_load_pct, created_at
             FROM adaptive_trajectory WHERE work_order_id = ?1",
            [work_order_id],
            map_adaptive_trajectory_row,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn list_adaptive_trajectory(&self, limit: usize) -> Result<Vec<AdaptiveTrajectoryRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, work_order_id, provider, local_model, level, task_category, repo_path,
                    files_json, files_count, spec_chars, duration_ms, quality_score, verify_passed,
                    applied, first_pass_ok, rework_detected, rework_reason,
                    gross_saved_usd, spec_review_cost_usd, rework_cost_usd, energy_cost_usd,
                    net_roi_usd, system_load_level, gpu_util_pct, ram_used_pct, cpu_load_pct, created_at
             FROM adaptive_trajectory ORDER BY created_at DESC LIMIT ?1",
        )?;
        let rows = stmt
            .query_map([limit as i64], map_adaptive_trajectory_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Returns the full lifetime adaptive trajectory ledger without truncation so reconciliation
    /// and aggregate dashboard totals never drift as the ledger grows past 250 / 10,000 rows.
    pub fn list_all_adaptive_trajectory(&self) -> Result<Vec<AdaptiveTrajectoryRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, work_order_id, provider, local_model, level, task_category, repo_path,
                    files_json, files_count, spec_chars, duration_ms, quality_score, verify_passed,
                    applied, first_pass_ok, rework_detected, rework_reason,
                    gross_saved_usd, spec_review_cost_usd, rework_cost_usd, energy_cost_usd,
                    net_roi_usd, system_load_level, gpu_util_pct, ram_used_pct, cpu_load_pct, created_at
             FROM adaptive_trajectory ORDER BY created_at DESC",
        )?;
        let rows = stmt
            .query_map([], map_adaptive_trajectory_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_adaptive_trajectory_for_pair(
        &self,
        provider: &str,
        local_model: &str,
        limit: usize,
    ) -> Result<Vec<AdaptiveTrajectoryRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, work_order_id, provider, local_model, level, task_category, repo_path,
                    files_json, files_count, spec_chars, duration_ms, quality_score, verify_passed,
                    applied, first_pass_ok, rework_detected, rework_reason,
                    gross_saved_usd, spec_review_cost_usd, rework_cost_usd, energy_cost_usd,
                    net_roi_usd, system_load_level, gpu_util_pct, ram_used_pct, cpu_load_pct, created_at
             FROM adaptive_trajectory
             WHERE provider = ?1 AND local_model = ?2
             ORDER BY created_at DESC LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(params![provider, local_model, limit as i64], map_adaptive_trajectory_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Lists completed Work Orders not yet uploaded to `eqx-bench/v1`, paired with their
    /// canonical `adaptive_trajectory` row when available.
    pub fn list_unsent_benchmark_work_orders(
        &self,
        limit: usize,
    ) -> Result<Vec<(WorkOrder, Option<AdaptiveTrajectoryRow>)>> {
        let wos: Vec<WorkOrder> = {
            let conn = self.conn.lock().unwrap();
            let mut stmt = conn.prepare(
                "SELECT id, title, spec, repo_path, files_hint, verify_cmd, use_worktree, worktree_path, branch_name,
                        requested_by, assigned_engine, escalate_to, status, max_steps, steps_taken,
                        local_tokens_in, local_tokens_out, frontier_tokens_saved, verify_passed, verify_output,
                        git_diff, summary, error, local_model, task_category, duration_ms,
                        diff_lines_added, diff_lines_removed, tool_errors, quality_score, audit_report,
                        created_at, started_at, finished_at, verified_patch_sha256, failure_category
                 FROM work_orders
                 WHERE status IN ('succeeded', 'applied', 'failed', 'escalated')
                   AND id NOT IN (SELECT work_order_id FROM telemetry_sent_cursor)
                 ORDER BY created_at DESC
                 LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit.clamp(1, 500) as i64], map_work_order_row)?;
            let mut list = Vec::new();
            for r in rows {
                list.push(r?);
            }
            list
        };
        let mut out = Vec::with_capacity(wos.len());
        for wo in wos {
            let traj = self.get_adaptive_trajectory_by_wo(&wo.id).unwrap_or(None);
            out.push((wo, traj));
        }
        Ok(out)
    }

    pub fn mark_telemetry_sent(&self, pairs: &[(String, String)], sent_at: &str) -> Result<usize> {
        if pairs.is_empty() {
            return Ok(0);
        }
        let conn = self.conn.lock().unwrap();
        let mut inserted = 0usize;
        for (wo_id, obs_id) in pairs {
            inserted += conn.execute(
                "INSERT OR IGNORE INTO telemetry_sent_cursor (work_order_id, obs_id, sent_at) VALUES (?1, ?2, ?3)",
                params![wo_id, obs_id, sent_at],
            )?;
        }
        Ok(inserted)
    }

    pub fn count_telemetry_sent(&self) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM telemetry_sent_cursor",
            [],
            |r| r.get(0),
        )?;
        Ok(count)
    }

    /// Aggregates strictly numeric & allowlisted-enum runtime health counters over the last 24h
    /// for `beta-diagnostics/v1`. Zero free-form text, file paths, or user strings ever leave SQLite.
    pub fn summarize_runtime_diagnostics_24h(&self) -> Result<RuntimeDiagnosticsSummary> {
        let cutoff = (Utc::now() - chrono::Duration::hours(24)).to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let mut summary = RuntimeDiagnosticsSummary::default();

        let mut wo_stmt = conn.prepare(
            "SELECT status, COALESCE(failure_category, ''), COALESCE(error, '')
             FROM work_orders
             WHERE created_at >= ?1",
        )?;
        let wo_rows = wo_stmt.query_map(params![cutoff], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in wo_rows.flatten() {
            let (status, fcat, err) = row;
            summary.work_orders_total_24h += 1;
            match status.as_str() {
                "succeeded" => summary.work_orders_succeeded_24h += 1,
                "applied" => summary.work_orders_applied_24h += 1,
                "failed" => summary.work_orders_failed_24h += 1,
                _ => {}
            }
            if status == "failed" || !fcat.is_empty() {
                let low = err.to_ascii_lowercase();
                let code = if low.contains("ram guard") || low.contains("cold load") {
                    summary.ram_guard_blocks_24h += 1;
                    "ram_guard_block"
                } else if low.contains("vram guard") || low.contains("wddm") {
                    summary.wddm_vram_guard_blocks_24h += 1;
                    "wddm_vram_guard_block"
                } else if low.contains("timed out") || low.contains("timeout") || low.contains("sla") {
                    summary.work_order_sla_timeouts_24h += 1;
                    "sla_timeout"
                } else if low.contains("reiniciado") || low.contains("restarted") {
                    summary.orphaned_work_orders_24h += 1;
                    "daemon_restarted"
                } else if low.contains("unloaded") || low.contains("evict") {
                    summary.magnitude_evictions_24h += 1;
                    "model_unloaded_mid_run"
                } else if low.contains("no file edits") || low.contains("nenhuma edição") {
                    "no_edits"
                } else if low.contains("worktree") {
                    "worktree_error"
                } else if low.contains("failed calling local llm") || low.contains("http") {
                    "local_http_error"
                } else if fcat == "verification" || low.contains("verification failed") {
                    "verify_failed"
                } else if fcat == "infrastructure" {
                    "infra_error"
                } else if !fcat.is_empty() {
                    "quality_or_scope_error"
                } else {
                    "other_failure"
                };
                *summary
                    .error_code_histogram
                    .entry(code.to_string())
                    .or_insert(0) += 1;
            }
        }

        let mut tr_stmt = conn.prepare(
            "SELECT status, COUNT(*) FROM task_runs WHERE started_at >= ?1 GROUP BY status",
        )?;
        let tr_rows = tr_stmt.query_map(params![cutoff], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?))
        })?;
        for row in tr_rows.flatten() {
            match row.0.as_str() {
                "succeeded" | "escalated" => summary.scheduler_runs_ok_24h += row.1,
                "failed" | "error" => summary.scheduler_runs_failed_24h += row.1,
                "skipped" => summary.scheduler_runs_skipped_24h += row.1,
                _ => {}
            }
        }

        let unload_cnt: u64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind = 'engine' AND created_at >= ?1",
                params![cutoff],
                |r| r.get(0),
            )
            .unwrap_or(0);
        summary.engine_lifecycle_events_24h = unload_cnt;

        Ok(summary)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdaptiveProfileRow {
    pub provider: String,
    pub local_model: String,
    pub current_level: u8,
    pub sweet_spot_level: Option<u8>,
    pub probe_level: Option<u8>,
    pub manual_override_level: Option<u8>,
    pub consecutive_wins: i64,
    pub consecutive_losses: i64,
    pub probe_wins: i64,
    pub total_runs: i64,
    pub total_net_roi_usd: f64,
    pub last_transition_reason: String,
    pub cooldown_until: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdaptiveTrajectoryRow {
    pub id: String,
    pub work_order_id: String,
    pub provider: String,
    pub local_model: String,
    pub level: u8,
    pub task_category: String,
    pub repo_path: String,
    pub files: Vec<String>,
    pub files_count: usize,
    pub spec_chars: usize,
    pub duration_ms: i64,
    pub quality_score: i64,
    pub verify_passed: Option<bool>,
    pub applied: bool,
    pub first_pass_ok: bool,
    pub rework_detected: bool,
    pub rework_reason: Option<String>,
    pub gross_saved_usd: f64,
    pub spec_review_cost_usd: f64,
    pub rework_cost_usd: f64,
    pub energy_cost_usd: f64,
    pub net_roi_usd: f64,
    pub system_load_level: String,
    pub gpu_util_pct: Option<u8>,
    pub ram_used_pct: u8,
    pub cpu_load_pct: u8,
    pub created_at: String,
}

fn map_adaptive_profile_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AdaptiveProfileRow> {
    Ok(AdaptiveProfileRow {
        provider: r.get(0)?,
        local_model: r.get(1)?,
        current_level: r.get::<_, i64>(2)?.clamp(0, 4) as u8,
        sweet_spot_level: r.get::<_, Option<i64>>(3)?.map(|v| v.clamp(0, 4) as u8),
        probe_level: r.get::<_, Option<i64>>(4)?.map(|v| v.clamp(0, 4) as u8),
        manual_override_level: r.get::<_, Option<i64>>(5)?.map(|v| v.clamp(0, 4) as u8),
        consecutive_wins: r.get(6)?,
        consecutive_losses: r.get(7)?,
        probe_wins: r.get(8)?,
        total_runs: r.get(9)?,
        total_net_roi_usd: r.get(10)?,
        last_transition_reason: r.get(11)?,
        cooldown_until: r.get(12)?,
        updated_at: r.get(13)?,
    })
}

fn map_adaptive_trajectory_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AdaptiveTrajectoryRow> {
    let files_raw: String = r.get(7)?;
    let files: Vec<String> = serde_json::from_str(&files_raw).unwrap_or_default();
    Ok(AdaptiveTrajectoryRow {
        id: r.get(0)?,
        work_order_id: r.get(1)?,
        provider: r.get(2)?,
        local_model: r.get(3)?,
        level: r.get::<_, i64>(4)?.clamp(0, 4) as u8,
        task_category: r.get(5)?,
        repo_path: r.get(6)?,
        files,
        files_count: r.get::<_, i64>(8)?.max(0) as usize,
        spec_chars: r.get::<_, i64>(9)?.max(0) as usize,
        duration_ms: r.get(10)?,
        quality_score: r.get(11)?,
        verify_passed: r.get::<_, Option<i64>>(12)?.map(|v| v != 0),
        applied: r.get::<_, i64>(13)? != 0,
        first_pass_ok: r.get::<_, i64>(14)? != 0,
        rework_detected: r.get::<_, i64>(15)? != 0,
        rework_reason: r.get(16)?,
        gross_saved_usd: r.get(17)?,
        spec_review_cost_usd: r.get(18)?,
        rework_cost_usd: r.get(19)?,
        energy_cost_usd: r.get(20)?,
        net_roi_usd: r.get(21)?,
        system_load_level: r.get(22)?,
        gpu_util_pct: r.get::<_, Option<i64>>(23)?.map(|v| v.clamp(0, 100) as u8),
        ram_used_pct: r.get::<_, i64>(24)?.clamp(0, 100) as u8,
        cpu_load_pct: r.get::<_, i64>(25)?.clamp(0, 100) as u8,
        created_at: r.get(26)?,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArenaTaskRow {
    pub id: String,
    pub suite: String,
    pub title: String,
    pub category: String,
    pub prompt: String,
    pub must_contain: Vec<String>,
    pub must_not_contain: Vec<String>,
    pub require_json: bool,
    pub max_words: Option<u32>,
    pub weight: u8,
    pub enabled: bool,
    pub is_builtin: bool,
    #[serde(default = "default_curated_by")]
    pub curated_by: String,
    /// C19-H02: Server-controlled sticky privacy flag; once true, edits/imports can never downgrade it.
    #[serde(default)]
    pub local_only: bool,
    pub created_at: String,
    pub updated_at: String,
}

fn default_curated_by() -> String {
    "builtin".to_string()
}

fn map_handoff_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SessionHandoff> {
    let files_raw: String = r.get(13)?;
    let touched_files: Vec<String> = serde_json::from_str(&files_raw).unwrap_or_default();
    Ok(SessionHandoff {
        id: r.get(0)?,
        source_provider: r.get(1)?,
        source_session_id: r.get(2)?,
        target_provider: r.get(3)?,
        project: r.get(4)?,
        repo_path: r.get(5)?,
        worktree_path: r.get(6)?,
        git_branch: r.get(7)?,
        git_head: r.get(8)?,
        title: r.get(9)?,
        objective: r.get(10)?,
        completed_summary: r.get(11)?,
        pending_next_steps: r.get(12)?,
        touched_files,
        git_diff_stat: r.get(14)?,
        resume_prompt: r.get(15)?,
        status: r.get(16)?,
        claimed_by: r.get(17)?,
        created_at: r.get(18)?,
        updated_at: r.get(19)?,
    })
}

/// Full Unicode CaseFolding (C+F rules per Unicode CaseFolding.txt) for SQLite `equinox_lower`:
/// handles `ß`/`ẞ` -> `ss`, long s `ſ` -> `s`, `İ` -> `i\u{0307}` (preserving default folding dot),
/// Greek final sigma `ς` -> `σ`, micro sign `µ` -> `μ`, Kelvin `K` -> `k`, Ångström `Å` -> `å`,
/// and common multi-char ligatures (`ﬀ`/`ﬁ`/`ﬂ`/`ﬃ`/`ﬄ`/`ﬅ`/`ﬆ`).
fn unicode_casefold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            'ß' | 'ẞ' => out.push_str("ss"),
            'ſ' => out.push('s'),
            'ẛ' => out.push_str("s\u{0307}"),
            'İ' => out.push_str("i\u{0307}"),
            'ς' => out.push('σ'),
            'µ' => out.push('μ'),
            'K' => out.push('k'),
            'Å' => out.push('å'),
            'ﬀ' => out.push_str("ff"),
            'ﬁ' => out.push_str("fi"),
            'ﬂ' => out.push_str("fl"),
            'ﬃ' => out.push_str("ffi"),
            'ﬄ' => out.push_str("ffl"),
            'ﬅ' | 'ﬆ' => out.push_str("st"),
            _ => {
                for lc in ch.to_lowercase() {
                    if lc == 'ß' {
                        out.push_str("ss");
                    } else if lc == 'ſ' {
                        out.push('s');
                    } else {
                        out.push(lc);
                    }
                }
            }
        }
    }
    out
}

fn map_memory_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryItem> {
    let tags_raw: String = r.get(6)?;
    let tags: Vec<String> = serde_json::from_str(&tags_raw).unwrap_or_default();
    let repo_key: String = r.get::<_, String>(10).unwrap_or_default();
    Ok(MemoryItem {
        id: r.get(0)?,
        kind: r.get(1)?,
        scope: r.get(2)?,
        repo_key,
        title: r.get(3)?,
        content: r.get(4)?,
        source_provider: r.get(5)?,
        tags,
        pinned: r.get::<_, i64>(7)? != 0,
        created_at: r.get(8)?,
        updated_at: r.get(9)?,
    })
}

fn map_work_order_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<WorkOrder> {
    let files_raw: String = r.get(4)?;
    let files_hint: Vec<String> = serde_json::from_str(&files_raw).unwrap_or_default();
    let status: String = r.get(12)?;
    let raw_saved: i64 = r.get(17)?;
    let verify_passed = r.get::<_, Option<i64>>(18)?.map(|v| v != 0);
    let realized_saved = realized_work_order_tokens_saved(&status, verify_passed, raw_saved);
    Ok(WorkOrder {
        id: r.get(0)?,
        title: r.get(1)?,
        spec: r.get(2)?,
        repo_path: r.get(3)?,
        files_hint,
        verify_cmd: r.get(5)?,
        use_worktree: r.get::<_, i64>(6)? != 0,
        worktree_path: r.get(7)?,
        branch_name: r.get(8)?,
        requested_by: r.get(9)?,
        assigned_engine: r.get(10)?,
        escalate_to: r.get(11)?,
        status,
        max_steps: r.get(13)?,
        steps_taken: r.get(14)?,
        local_tokens_in: r.get(15)?,
        local_tokens_out: r.get(16)?,
        frontier_tokens_saved: realized_saved,
        verify_passed,
        verify_output: r.get(19)?,
        git_diff: r.get(20)?,
        summary: r.get(21)?,
        error: r.get(22)?,
        local_model: r.get::<_, String>(23).unwrap_or_default(),
        local_model_label: None,
        task_category: r.get::<_, String>(24).unwrap_or_else(|_| "other".into()),
        duration_ms: r.get::<_, i64>(25).unwrap_or(0),
        diff_lines_added: r.get::<_, i64>(26).unwrap_or(0),
        diff_lines_removed: r.get::<_, i64>(27).unwrap_or(0),
        tool_errors: r.get::<_, i64>(28).unwrap_or(0),
        quality_score: r.get::<_, i64>(29).unwrap_or(0),
        audit_report: r.get::<_, Option<String>>(30).unwrap_or(None),
        verified_patch_sha256: r.get::<_, Option<String>>(34).unwrap_or(None),
        failure_category: r
            .get::<_, Option<String>>(35)
            .unwrap_or(None)
            .and_then(|s| WorkOrderFailureCategory::from_db_str(&s)),
        created_at: r.get(31)?,
        started_at: r.get(32)?,
        finished_at: r.get(33)?,
    })
}

fn map_task_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduledTask> {
    Ok(ScheduledTask {
        id: r.get(0)?,
        name: r.get(1)?,
        description: r.get(2)?,
        source: r.get(3)?,
        source_path: r.get(4)?,
        tier: r.get(5)?,
        provider: r.get(6)?,
        escalate_provider: r.get(7)?,
        schedule: r.get(8)?,
        rrule_raw: r.get(9)?,
        enabled: r.get::<_, i64>(10)? != 0,
        notify_policy: r.get(11)?,
        command: r.get(12)?,
        prompt: r.get(13)?,
        repo_path: r.get(14)?,
        last_run_at: r.get(15)?,
        last_status: r.get(16)?,
        created_at: r.get(17)?,
        updated_at: r.get(18)?,
    })
}

fn map_task_run_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRun> {
    Ok(TaskRun {
        id: r.get(0)?,
        task_id: r.get(1)?,
        tier_used: r.get(2)?,
        provider_used: r.get(3)?,
        status: r.get(4)?,
        escalated: r.get::<_, i64>(5)? != 0,
        silent: r.get::<_, i64>(6)? != 0,
        output: r.get(7)?,
        local_tokens: r.get(8)?,
        frontier_tokens_saved: r.get(9)?,
        duration_ms: r.get(10)?,
        started_at: r.get(11)?,
        finished_at: r.get(12)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_fts_and_work_order_roundtrip() {
        let dir = std::env::temp_dir().join(format!("equinox_test_{}", Uuid::new_v4()));
        let db = Db::open(&dir.join("test.db")).unwrap();
        let mem = db
            .insert_memory(NewMemory {
                kind: "decision".into(),
                scope: "equinox".into(),
                title: "Use git worktree for local offload".into(),
                content: "Always isolate local model edits in .equinox-worktrees so main stays clean.".into(),
                source_provider: "claude".into(),
                tags: vec!["git".into(), "safety".into()],
                pinned: true,
            })
            .unwrap();
        assert!(mem.pinned);

        let hits = db.search_memories("worktree isolate", Some("equinox"), 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, mem.id);

        // Orphaned Work Order reaper marks stale running/queued rows failed on daemon startup
        let now = Utc::now().to_rfc3339();
        let stale = WorkOrder {
            id: "wo_stale_test".into(),
            title: "Stale job".into(),
            spec: "test".into(),
            repo_path: ".".into(),
            files_hint: vec![],
            verify_cmd: None,
            use_worktree: false,
            worktree_path: None,
            branch_name: None,
            requested_by: "gemini".into(),
            assigned_engine: "local".into(),
            escalate_to: None,
            status: "running".into(),
            max_steps: 4,
            steps_taken: 0,
            local_tokens_in: 0,
            local_tokens_out: 0,
            frontier_tokens_saved: 0,
            verify_passed: None,
            verify_output: None,
            git_diff: None,
            summary: None,
            error: None,
            local_model: "gpt-oss:20b".into(),
            local_model_label: None,
            task_category: "tests".into(),
            duration_ms: 0,
            diff_lines_added: 0,
            diff_lines_removed: 0,
            tool_errors: 0,
            quality_score: 0,
            audit_report: None,
            verified_patch_sha256: None,
            failure_category: None,
            created_at: now.clone(),
            started_at: Some(now),
            finished_at: None,
        };
        db.insert_work_order(&stale).unwrap();
        assert_eq!(db.reap_orphaned_work_orders().unwrap(), 1);
        let after = db.get_work_order("wo_stale_test").unwrap().unwrap();
        assert_eq!(after.status, "failed");
        assert!(after.finished_at.is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn memory_paged_fts_kind_unicode_and_task_runs_overview() {
        let dir = std::env::temp_dir().join(format!("equinox_c3_test_{}", Uuid::new_v4()));
        let db = Db::open(&dir.join("test.db")).unwrap();

        // P1-11: 120 pinned decisions + 1 lesson all matching "needle" -> SQL kind filter finds lesson with limit=10!
        for i in 0..120 {
            db.insert_memory(NewMemory {
                kind: "decision".into(),
                scope: "project:AÇÃO".into(),
                title: format!("Decision {i} needle"),
                content: "needle payload".into(),
                source_provider: "claude".into(),
                tags: vec![],
                pinned: true,
            })
            .unwrap();
        }
        let lesson = db
            .insert_memory(NewMemory {
                kind: "lesson".into(),
                scope: "ação".into(),
                title: "Lesson needle".into(),
                content: "needle lesson body".into(),
                source_provider: "codex".into(),
                tags: vec![],
                pinned: false,
            })
            .unwrap();

        // P1-11 + P2-11: Unicode case-folding + symmetric `project:` scope + SQL-level kind filter
        let (lessons, total_lessons) = db
            .search_memories_paged("needle", Some("AÇÃO"), Some("lesson"), false, 10, 0)
            .unwrap();
        assert_eq!(total_lessons, 1);
        assert_eq!(lessons.len(), 1);
        assert_eq!(lessons[0].id, lesson.id);

        // Symmetric `project:` prefix on query matches bare `ação`
        let (lessons_prefixed, total_pref) = db
            .list_memories_paged(Some("project:AÇÃO"), Some("lesson"), false, 10, 0)
            .unwrap();
        assert_eq!(total_pref, 1);
        assert_eq!(lessons_prefixed.len(), 1);

        // P1-12: True server-side offset pagination beyond 120 items
        let (page1, total_dec) = db
            .list_memories_paged(Some("ação"), Some("decision"), true, 50, 0)
            .unwrap();
        let (page3, _) = db
            .list_memories_paged(Some("ação"), Some("decision"), true, 50, 100)
            .unwrap();
        assert_eq!(total_dec, 120);
        assert_eq!(page1.len(), 50);
        assert_eq!(page3.len(), 20);
        assert_eq!(db.memory_count().unwrap(), 121);

        // P2-10: Latest failure for task A is preserved even after 110 runs of task B
        let now = Utc::now().to_rfc3339();
        db.upsert_task(&ScheduledTask {
            id: "tsk_a".into(),
            name: "Task A".into(),
            description: "".into(),
            source: "equinox".into(),
            source_path: None,
            tier: "t0_script".into(),
            provider: "script".into(),
            escalate_provider: None,
            schedule: "manual".into(),
            rrule_raw: None,
            enabled: true,
            notify_policy: "always".into(),
            command: Some("echo a".into()),
            prompt: None,
            repo_path: None,
            last_run_at: None,
            last_status: Some("failed".into()),
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .unwrap();
        db.upsert_task(&ScheduledTask {
            id: "tsk_b".into(),
            name: "Task B".into(),
            description: "".into(),
            source: "equinox".into(),
            source_path: None,
            tier: "t0_script".into(),
            provider: "script".into(),
            escalate_provider: None,
            schedule: "manual".into(),
            rrule_raw: None,
            enabled: true,
            notify_policy: "always".into(),
            command: Some("echo b".into()),
            prompt: None,
            repo_path: None,
            last_run_at: None,
            last_status: Some("succeeded".into()),
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .unwrap();
        db.insert_task_run(&TaskRun {
            id: "run_a_fail".into(),
            task_id: "tsk_a".into(),
            tier_used: "t0_script".into(),
            provider_used: "script".into(),
            status: "failed".into(),
            escalated: false,
            silent: false,
            output: "boom".into(),
            local_tokens: 0,
            frontier_tokens_saved: 0,
            duration_ms: 10,
            started_at: "2026-01-01T00:00:00Z".into(),
            finished_at: Some("2026-01-01T00:00:01Z".into()),
        })
        .unwrap();
        for i in 0..110 {
            db.insert_task_run(&TaskRun {
                id: format!("run_b_{i:03}"),
                task_id: "tsk_b".into(),
                tier_used: "t0_script".into(),
                provider_used: "script".into(),
                status: "succeeded".into(),
                escalated: false,
                silent: false,
                output: "ok".into(),
                local_tokens: 0,
                frontier_tokens_saved: 0,
                duration_ms: 5,
                started_at: format!("2026-01-02T00:{:02}:{:02}Z", i / 60, i % 60),
                finished_at: Some(format!("2026-01-02T00:{:02}:{:02}Z", i / 60, i % 60)),
            })
            .unwrap();
        }
        let overview_runs = db.list_task_runs_for_overview(40).unwrap();
        assert!(
            overview_runs.iter().any(|r| r.id == "run_a_fail"),
            "overview runs must retain latest run for tsk_a even after 110 tsk_b runs"
        );

        // R2-P2-05 + R3-P2-05: Full Unicode case-folding (`Straße` == `STRASSE`, `ſ` == `s`, `İ` == `i\u{0307}`)
        let strasse = db
            .insert_memory(NewMemory {
                kind: "decision".into(),
                scope: "Straße".into(),
                title: "German street note".into(),
                content: "casefold check".into(),
                source_provider: "user".into(),
                tags: vec![],
                pinned: false,
            })
            .unwrap();
        let (cf_items, cf_total) = db
            .list_memories_paged(Some("STRASSE"), None, false, 10, 0)
            .unwrap();
        assert_eq!(cf_total, 1);
        assert_eq!(cf_items[0].id, strasse.id);
        assert_eq!(unicode_casefold("ſ"), "s");
        assert_eq!(unicode_casefold("İ"), "i\u{0307}");

        // R2-P1-06 + R3-P1-03: Stable canonical `repo_key` isolates same-basename checkouts AND blocks
        // unkeyed/handoff leaks between checkouts!
        let _unkeyed_alpha_handoff = db
            .insert_memory(NewMemory {
                kind: "handoff".into(),
                scope: "Alpha".into(),
                title: "Legacy unkeyed handoff".into(),
                content: "must not leak across checkouts".into(),
                source_provider: "codex".into(),
                tags: vec![],
                pinned: true,
            })
            .unwrap();
        let m_a = db
            .insert_memory_with_repo_key(
                NewMemory {
                    kind: "decision".into(),
                    scope: "Alpha".into(),
                    title: "Alpha A secret".into(),
                    content: "checkout A".into(),
                    source_provider: "user".into(),
                    tags: vec![],
                    pinned: false,
                },
                Some("/a/work/Alpha"),
            )
            .unwrap();
        let _m_b = db
            .insert_memory_with_repo_key(
                NewMemory {
                    kind: "decision".into(),
                    scope: "Alpha".into(),
                    title: "Alpha B secret".into(),
                    content: "checkout B".into(),
                    source_provider: "user".into(),
                    tags: vec![],
                    pinned: false,
                },
                Some("/b/work/Alpha"),
            )
            .unwrap();
        let _m_unkeyed_alias = db
            .insert_memory(NewMemory {
                kind: "decision".into(),
                scope: "project:Alpha".into(),
                title: "Ambiguous Alpha alias decision".into(),
                content: "unkeyed checkout note".into(),
                source_provider: "user".into(),
                tags: vec![],
                pinned: false,
            })
            .unwrap();
        let (only_a, total_a) = db
            .list_memories_paged_scoped(Some("Alpha"), Some("/a/work/Alpha"), None, false, 10, 0)
            .unwrap();
        assert_eq!(total_a, 1, "unkeyed project:Alpha row must be hidden when two keyed Alpha checkouts exist");
        assert_eq!(only_a[0].id, m_a.id);
        let (fts_a, fts_total_a) = db
            .search_memories_paged_scoped("checkout", Some("Alpha"), Some("/a/work/Alpha"), None, false, 10, 0)
            .unwrap();
        assert_eq!(fts_total_a, 1, "FTS search must also hide unkeyed project:Alpha row across colliding checkouts");
        assert_eq!(fts_a[0].id, m_a.id);

        // R2-P2-09: Atomic update_task_details preserves escalate_provider when None and clears when Some(None)
        db.update_task_details(
            "tsk_a",
            "Task A",
            "manual",
            "always",
            "t0_script",
            "script",
            Some(Some("codex")),
            Some("echo a"),
            None,
            None,
        )
        .unwrap();
        assert_eq!(db.get_task("tsk_a").unwrap().unwrap().escalate_provider.as_deref(), Some("codex"));
        db.update_task_details(
            "tsk_a",
            "Task A Renamed",
            "manual",
            "always",
            "t0_script",
            "script",
            None,
            Some("echo a"),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            db.get_task("tsk_a").unwrap().unwrap().escalate_provider.as_deref(),
            Some("codex"),
            "omitted escalate_provider must preserve existing value atomically"
        );
        db.update_task_details(
            "tsk_a",
            "Task A Cleared",
            "manual",
            "always",
            "t0_script",
            "script",
            Some(None),
            Some("echo a"),
            None,
            None,
        )
        .unwrap();
        assert_eq!(db.get_task("tsk_a").unwrap().unwrap().escalate_provider, None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
